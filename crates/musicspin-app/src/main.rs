#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use musicspin_core::accent::{AccentPalette, Rgb};
use musicspin_core::audio::equalizer::{
    delete_user_preset, find_any_preset, format_preset_label, list_user_presets,
    matching_any_preset, save_user_preset, EqualizerSettings, BAND_COUNT, BAND_LABELS,
    BUILTIN_PRESETS,
};
use musicspin_core::audio::loudness::measure_file_loudness;
use musicspin_core::audio::normalization::NormalizationSettings;
use musicspin_core::audio::output::{AudioOutputProvider, DefaultDeviceProbe, SystemAudioProvider};
use musicspin_core::audio::TrackFormat;
use musicspin_core::covers;
use musicspin_core::db::{AlbumSummary, LibraryDb, PlaylistSummary, ScanReport, TrackRecord};
use musicspin_core::ipc::{
    capture_and_takeover_running_player, dispatch_ipc_command, resolve_targets, IpcClient,
    IpcCommand, IpcServer, LiveControlContext, LiveHandoverSnapshot, PendingIpcCall,
};
use musicspin_core::media_controls::{apply_media_command, MediaCommand, OsMediaControls};
use musicspin_core::paths::DataDirectory;
use musicspin_core::playback::engine::PlaybackEngine;
use musicspin_core::playback::{PlaybackState, RepeatMode};
use musicspin_core::playlist_io::{export_playlist_file, import_playlist_file};
use musicspin_core::queue::PersistedQueue;
use musicspin_core::radio::{
    build_radio_preview, count_radio_matches, suggest_radio_filters, RadioBuildPreview,
    RadioFilter, RadioSuggestion, RadioToken, RadioTokenKind, RecentStation, StationsFile,
};
use musicspin_core::settings::{AppSettings, MAX_SPIN_SPEED_RPM, MIN_SPIN_SPEED_RPM};
use musicspin_core::skins::{
    discover_skins_from_dirs, find_skin_by_id, DiscSkin, JEWEL_CASE_SKIN_ID,
};
use musicspin_core::tray::{format_tray_tooltip, is_no_tray_env, TrayLock, APP_TRAY_NAME, TRAY_ARG};
use musicspin_core::updater::{is_auto_update_disabled_env, spawn_restarted_app};
use musicspin_core::watcher::{LibraryWatcher, DEFAULT_WATCH_DEBOUNCE};
use slint::winit_030::WinitWindowAccessor;
use slint::{
    Color, Image, LogicalSize, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, Timer,
    TimerMode, VecModel,
};

mod playback_controls;
mod taskbar_controls;
mod updater_ui;

use playback_controls::{
    bar_fraction_to_volume_pct, format_volume, next_repeat_mode, parse_typed_volume,
    previous_restarts, repeat_mode_to_int, round_for_unit, step_volume_pct, volume_icon_state,
    volume_to_bar_fraction, UNMUTE_LEVEL_PCT,
};
use taskbar_controls::{TaskbarCommand, TaskbarMediaState, TaskbarToolbar};
use updater_ui::UpdateController;

slint::include_modules!();

const EXPANDED_W: f32 = 560.0;
const COMPACT_W: f32 = 264.0;
const WINDOW_H: f32 = 382.0;

const MARQUEE_SPEED_PX_PER_SEC: f32 = 36.0;
const MARQUEE_REST_SECS: f64 = 1.2;

const LIST_VIEWPORT_H: f32 = 246.0;
const QUEUE_ROW_STRIDE: f32 = 34.0;
const ALBUM_ROW_STRIDE: f32 = 49.0;
const SONG_ROW_STRIDE: f32 = 40.0;
const WINDOW_OVERSCAN: usize = 3;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ListOptions {
    pub sort_by: i32,     // 0=Name, 1=Artist, 2=Album, 3=Year, 4=Duration
    pub sort_desc: bool,
    pub group_by: i32,    // 0=None, 1=Artist, 2=Album, 3=Year, 4=Genre
    pub filter_mode: i32, // 0=All, 1=Hi-Res, 2=Lossless, 3=Favorites
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum GroupedRow<T> {
    Header(String),
    Item(T),
}

struct ThumbReq {
    album_id: String,
    sample_path: PathBuf,
}

struct ThumbRes {
    album_id: String,
    rgba: Option<(Vec<u8>, u32, u32)>,
}

enum LibraryScanEvent {
    Status(String),
    Finished(Result<ScanReport, String>),
    Cancelled,
}

struct UiState {
    audio_provider: Arc<dyn AudioOutputProvider>,
    engine: PlaybackEngine,
    current_accent: AccentPalette,
    last_track_id: Option<String>,
    last_queue_sig: (usize, Option<usize>, bool),
    volume_pct: f64,
    muted: bool,
    volume_in_db: bool,
    repeat_mode: RepeatMode,
    eq_settings: EqualizerSettings,
    watch_enabled: bool,
    watcher: LibraryWatcher,
    bg_scan_rx: Option<mpsc::Receiver<LibraryScanEvent>>,
    bg_scan_queued: bool,
    status_notice_until: Option<Instant>,
    bg_loudness_running: bool,
    ipc_rx: Option<mpsc::Receiver<PendingIpcCall>>,
    media_controls: Option<OsMediaControls>,
    media_rx: Option<mpsc::Receiver<MediaCommand>>,
    taskbar_toolbar: Option<TaskbarToolbar>,
    taskbar_attach_attempted: bool,
    current_cover_path: Option<PathBuf>,
    fallback_cover_rgba: Option<(Vec<u8>, u32, u32)>,
    current_cover_rgba: Option<(Vec<u8>, u32, u32)>,
    cached_blur_key: Option<(Option<PathBuf>, u32)>,
    spin_speed_rpm: f64,
    tray: Option<AppTrayIcon>,
    last_tray_tooltip: String,
    last_tray_playing: bool,
    library_db_path: PathBuf,
    queue_path: PathBuf,
    stations_path: PathBuf,
    covers_dir: PathBuf,
    output_devices: Vec<Option<String>>,
    default_device_name: String,
    configured_device: Option<String>,
    device_refresh_rx: Option<mpsc::Receiver<(Vec<Option<String>>, String)>>,
    thumb_cache: HashMap<String, Option<Image>>,
    thumb_pending: HashSet<String>,
    thumb_tx: mpsc::Sender<ThumbReq>,
    thumb_rx: mpsc::Receiver<ThumbRes>,
    search_query: String,
    list_options: ListOptions,
    view_mode: i32,
    all_tracks: Vec<TrackRecord>,
    all_albums: Vec<AlbumSummary>,
    all_playlists: Vec<PlaylistSummary>,
    lossless_albums: HashSet<String>,
    favorite_ids: HashSet<String>,
    favorite_albums: HashSet<String>,
    favorite_tracks: Vec<TrackRecord>,
    cached_queue_rows: Vec<QueueTrackItem>,
    queue_window: (usize, usize),
    queue_scroll_y: f32,
    cached_album_rows: Vec<GroupedRow<AlbumSummary>>,
    albums_window: (usize, usize),
    albums_scroll_y: f32,
    cached_song_rows: Vec<SongListItem>,
    songs_window: (usize, usize),
    songs_scroll_y: f32,
    cached_fav_rows: Vec<SongListItem>,
    favs_window: (usize, usize),
    favs_scroll_y: f32,
    skins_dir: PathBuf,
    available_skins: Vec<DiscSkin>,
    radio_builder: RadioBuilderState,
    recent_stations_cache: Vec<RecentStation>,
    updater: UpdateController,
    restart_exe_on_exit: Option<PathBuf>,
}

const RADIO_SUGGESTION_LIMIT: usize = 16;

#[derive(Debug, Clone, Default)]
struct RadioBuilderState {
    tokens: Vec<RadioToken>,
    draft: String,
    hi_res: bool,
    favorites: bool,
    prefer_favorites: bool,
    active_facet: Option<RadioTokenKind>,
    suggestions: Vec<RadioSuggestion>,
    selected_suggestion: Option<usize>,
    suggestions_dismissed: bool,
}

impl RadioBuilderState {
    fn facet_from_id(id: i32) -> Option<RadioTokenKind> {
        match id {
            1 => Some(RadioTokenKind::Genre),
            2 => Some(RadioTokenKind::Artist),
            3 => Some(RadioTokenKind::Year),
            4 => Some(RadioTokenKind::Format),
            _ => None,
        }
    }

    fn facet_to_id(kind: Option<RadioTokenKind>) -> i32 {
        match kind {
            Some(RadioTokenKind::Genre) => 1,
            Some(RadioTokenKind::Artist) => 2,
            Some(RadioTokenKind::Year) => 3,
            Some(RadioTokenKind::Format) => 4,
            _ => 0,
        }
    }

    fn has_filters(&self) -> bool {
        !self.tokens.is_empty()
            || !self.draft.trim().is_empty()
            || self.hi_res
            || self.favorites
            || self.prefer_favorites
    }

    fn add_or_update_token(&mut self, token: RadioToken) {
        if let Some(existing) = self.tokens.iter_mut().find(|t| t.matches_identity(&token)) {
            existing.excluded = token.excluded;
            existing.value = token.value;
        } else {
            self.tokens.push(token);
        }
    }

    fn set_draft(&mut self, text: String) {
        self.draft = text;
        self.selected_suggestion = None;
        self.suggestions_dismissed = false;
    }

    fn step_suggestion(&mut self, delta: i32) {
        if self.suggestions.is_empty() {
            self.selected_suggestion = None;
            return;
        }
        let len = self.suggestions.len();
        self.selected_suggestion = Some(match (self.selected_suggestion, delta >= 0) {
            (None, true) => 0,
            (None, false) => len - 1,
            (Some(i), true) => (i + 1) % len,
            (Some(i), false) => (i + len - 1) % len,
        });
    }

    fn commit_draft(&mut self) -> Result<bool, String> {
        if let Some(idx) = self.selected_suggestion {
            if self.pick_suggestion(idx, false) {
                return Ok(true);
            }
        }
        match RadioToken::parse_input(&self.draft) {
            Ok(Some(tok)) => {
                self.add_or_update_token(tok);
                self.draft.clear();
                self.active_facet = None;
                self.selected_suggestion = None;
                self.suggestions_dismissed = false;
                Ok(true)
            }
            Ok(None) => Ok(false),
            Err(musicspin_core::Error::InvalidArgument(msg)) => Err(msg),
            Err(other) => Err(other.to_string()),
        }
    }

    fn pick_suggestion(&mut self, index: usize, force_exclude: bool) -> bool {
        let Some(sug) = self.suggestions.get(index).cloned() else {
            return false;
        };
        let tok = sug.to_token(if force_exclude { Some(true) } else { None });
        self.add_or_update_token(tok);
        self.draft.clear();
        self.active_facet = None;
        self.selected_suggestion = None;
        self.suggestions_dismissed = false;
        true
    }

    fn toggle_chip(&mut self, index: usize) {
        if let Some(tok) = self.tokens.get_mut(index) {
            tok.excluded = !tok.excluded;
        }
    }

    fn remove_chip(&mut self, index: usize) {
        if index < self.tokens.len() {
            self.tokens.remove(index);
        }
    }

    fn toggle_facet(&mut self, facet_id: i32) {
        let target = Self::facet_from_id(facet_id);
        self.selected_suggestion = None;
        if self.active_facet == target {
            self.active_facet = None;
        } else {
            self.active_facet = target;
            self.suggestions_dismissed = false;
        }
    }

    fn dismiss_suggestions(&mut self) {
        self.active_facet = None;
        self.selected_suggestion = None;
        self.suggestions_dismissed = true;
    }

    fn toggle_flag(&mut self, flag_id: i32) {
        match flag_id {
            0 => self.hi_res = !self.hi_res,
            1 => {
                self.favorites = !self.favorites;
                if self.favorites {
                    self.prefer_favorites = false;
                }
            }
            2 => {
                self.prefer_favorites = !self.prefer_favorites;
                if self.prefer_favorites {
                    self.favorites = false;
                }
            }
            _ => {}
        }
    }

    fn clear(&mut self) {
        self.tokens.clear();
        self.draft.clear();
        self.hi_res = false;
        self.favorites = false;
        self.prefer_favorites = false;
        self.active_facet = None;
        self.suggestions.clear();
        self.selected_suggestion = None;
        self.suggestions_dismissed = false;
    }

    fn load_filter(&mut self, filter: &RadioFilter) {
        self.tokens = filter.to_tokens();
        self.draft.clear();
        self.hi_res = filter.hi_res;
        self.favorites = filter.favorites;
        self.prefer_favorites = filter.prefer_favorites;
        self.active_facet = None;
        self.selected_suggestion = None;
        self.suggestions_dismissed = false;
    }

    fn preview(&self) -> RadioBuildPreview {
        build_radio_preview(
            &self.tokens,
            &self.draft,
            self.hi_res,
            self.favorites,
            self.prefer_favorites,
        )
    }

    fn recompute_suggestions(&mut self, tracks: &[TrackRecord]) {
        if self.suggestions_dismissed && self.active_facet.is_none() {
            self.suggestions.clear();
            self.selected_suggestion = None;
            return;
        }
        self.suggestions = suggest_radio_filters(
            tracks,
            self.active_facet,
            &self.draft,
            &self.tokens,
            RADIO_SUGGESTION_LIMIT,
        );
        if self
            .selected_suggestion
            .is_some_and(|i| i >= self.suggestions.len())
        {
            self.selected_suggestion = None;
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct AppLaunchArgs {
    tray_only: bool,
    no_tray: bool,
    data_dir: Option<PathBuf>,
}

fn parse_app_args<I, S>(args: I) -> AppLaunchArgs
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut parsed = AppLaunchArgs::default();
    let mut iter = args.into_iter().skip(1);
    while let Some(arg) = iter.next() {
        let s = arg.as_ref();
        if s == TRAY_ARG {
            parsed.tray_only = true;
        } else if s == "--no-tray" {
            parsed.no_tray = true;
        } else if s == "--data-dir" {
            if let Some(val) = iter.next() {
                let trimmed = val.as_ref().trim();
                if !trimmed.is_empty() {
                    parsed.data_dir = Some(PathBuf::from(trimmed));
                }
            }
        } else if let Some(val) = s.strip_prefix("--data-dir=") {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                parsed.data_dir = Some(PathBuf::from(trimmed));
            }
        }
    }
    parsed
}

fn run_tray_only(data_dir: &DataDirectory) -> Result<(), Box<dyn std::error::Error>> {
    let Some(_tray_lock) = TrayLock::try_acquire(&data_dir.tray_lock_file()) else {
        return Ok(());
    };
    let ipc_path = data_dir.ipc_file();
    if IpcClient::probe(&ipc_path).is_none() {
        return Ok(());
    }

    // Tray-only mode has no window; select winit + software renderer to avoid loading GPU/Skia drivers.
    let _ = slint::BackendSelector::new()
        .backend_name("winit".into())
        .renderer_name("software".into())
        .select();

    let tray = AppTrayIcon::new()?;
    tray.set_show_window_item(false);
    tray.set_tray_tooltip(SharedString::from(APP_TRAY_NAME));

    {
        let p = ipc_path.clone();
        tray.on_toggle_play(move || {
            let _ = IpcClient::send(&p, IpcCommand::Toggle);
        });
    }
    {
        let p = ipc_path.clone();
        tray.on_next_track(move || {
            let _ = IpcClient::send(&p, IpcCommand::Next);
        });
    }
    {
        let p = ipc_path.clone();
        tray.on_prev_track(move || {
            let _ = IpcClient::send(&p, IpcCommand::Prev);
        });
    }
    {
        let p = ipc_path.clone();
        let weak = tray.as_weak();
        tray.on_quit_app(move || {
            let _ = IpcClient::send(&p, IpcCommand::Quit);
            if let Some(t) = weak.upgrade() {
                let _ = t.hide();
            }
            let _ = slint::quit_event_loop();
        });
    }

    let poll_timer = Timer::default();
    {
        let weak = tray.as_weak();
        let p = ipc_path.clone();
        let last_state = RefCell::new((false, APP_TRAY_NAME.to_string()));
        poll_timer.start(TimerMode::Repeated, Duration::from_millis(400), move || {
            let Some(t) = weak.upgrade() else { return };
            match IpcClient::status(&p) {
                Ok(live) => {
                    let is_playing = live.playback.state == PlaybackState::Playing;
                    let tip = format_tray_tooltip(&live.playback);
                    let mut prev = last_state.borrow_mut();
                    if prev.0 != is_playing {
                        t.set_playing(is_playing);
                        prev.0 = is_playing;
                    }
                    if prev.1 != tip {
                        t.set_tray_tooltip(SharedString::from(tip.as_str()));
                        prev.1 = tip;
                    }
                }
                Err(_) => {
                    let _ = t.hide();
                    let _ = slint::quit_event_loop();
                }
            }
        });
    }

    slint::run_event_loop()?;
    drop(tray);
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let launch_args = parse_app_args(std::env::args());
    let data_dir = DataDirectory::resolve(launch_args.data_dir);
    data_dir.ensure_exists()?;
    if launch_args.tray_only {
        return run_tray_only(&data_dir);
    }
    let settings_path = data_dir.settings_file();
    // If a headless CLI player is already running for this data dir, capture its live queue/position
    // and cleanly stop it before taking over ipc.json and the audio device.
    let handover = capture_and_takeover_running_player(&data_dir.ipc_file());
    let settings = Rc::new(RefCell::new(AppSettings::load(&settings_path)?));
    let db = Rc::new(RefCell::new(LibraryDb::open(&data_dir.library_db())?));

    let provider: Arc<dyn AudioOutputProvider> = Arc::new(SystemAudioProvider);
    let output_devices: Vec<Option<String>> = vec![None];
    let default_device_name = "System default".to_string();

    let mut engine = PlaybackEngine::new(Arc::clone(&provider));
    let (
        configured_device,
        initial_volume_pct,
        initial_muted,
        initial_in_db,
        initial_repeat,
        initial_eq,
        initial_watch,
    ) = {
        let s = settings.borrow();
        let in_db = s.volume_in_decibels;
        let vol_pct = round_for_unit((s.volume * 100.0).clamp(0.0, 100.0), in_db);
        let repeat = RepeatMode::parse(&s.repeat);
        let eq = EqualizerSettings::from_app_settings(&s);
        let norm = NormalizationSettings::from_app_settings(&s);
        engine.set_gapless(s.gapless);
        engine.set_volume(if s.muted { 0.0 } else { (vol_pct / 100.0) as f32 });
        engine.set_repeat(repeat);
        engine.set_shuffle(s.shuffle);
        engine.set_equalizer(eq.clone());
        engine.set_normalization(norm);
        let _ = engine.set_exclusive(s.exclusive_mode);
        let _ = engine.set_device_name(s.output_device.clone());
        (
            s.output_device.clone(),
            vol_pct,
            s.muted,
            in_db,
            repeat,
            eq,
            s.watch_library,
        )
    };

    let (thumb_tx, worker_rx) = mpsc::channel::<ThumbReq>();
    let (worker_tx, thumb_rx) = mpsc::channel::<ThumbRes>();
    let worker_covers_dir = data_dir.covers_dir();
    let _ = thread::Builder::new()
        .name("musicspin-thumbs".into())
        .spawn(move || {
            while let Ok(req) = worker_rx.recv() {
                let rgba = covers::load_or_cache_thumb(
                    &worker_covers_dir,
                    &req.album_id,
                    &req.sample_path,
                )
                .ok()
                .flatten()
                .map(|t| (t.rgba, t.width, t.height));
                if worker_tx
                    .send(ThumbRes {
                        album_id: req.album_id,
                        rgba,
                    })
                    .is_err()
                {
                    break;
                }
            }
        });

    let (_ipc_server, ipc_rx) = match IpcServer::start_channel(data_dir.ipc_file(), None) {
        Ok((srv, rx)) => (Some(srv), Some(rx)),
        Err(err) => {
            eprintln!("warning: failed to start local IPC server: {err}");
            (None, None)
        }
    };

    let want_tray = settings.borrow().tray_icon
        && !launch_args.no_tray
        && !is_no_tray_env(|k| std::env::var(k).ok());
    let _tray_lock = if want_tray {
        TrayLock::try_acquire(&data_dir.tray_lock_file())
    } else {
        None
    };
    let tray = if want_tray && _tray_lock.is_some() {
        match AppTrayIcon::new() {
            Ok(t) => {
                t.set_show_window_item(true);
                t.set_tray_tooltip(SharedString::from(APP_TRAY_NAME));
                Some(t)
            }
            Err(err) => {
                eprintln!("warning: failed to create system tray icon: {err}");
                None
            }
        }
    } else {
        None
    };

    let (media_controls, media_rx) = match OsMediaControls::attach(None) {
        Some((mc, rx)) => (Some(mc), Some(rx)),
        None => (None, None),
    };

    let initial_spin_speed_rpm = settings.borrow().effective_spin_speed_rpm();
    let fallback_cover_rgba =
        covers::decode_rgba_bytes(include_bytes!("../../../assets/app-icon.png"));

    let ui_state = Rc::new(RefCell::new(UiState {
        audio_provider: provider,
        engine,
        current_accent: AccentPalette::default(),
        last_track_id: None,
        last_queue_sig: (usize::MAX, None, false),
        volume_pct: initial_volume_pct,
        muted: initial_muted,
        volume_in_db: initial_in_db,
        repeat_mode: initial_repeat,
        eq_settings: initial_eq,
        watch_enabled: initial_watch,
        watcher: LibraryWatcher::new(DEFAULT_WATCH_DEBOUNCE),
        bg_scan_rx: None,
        bg_scan_queued: false,
        status_notice_until: None,
        bg_loudness_running: false,
        ipc_rx,
        media_controls,
        media_rx,
        taskbar_toolbar: None,
        taskbar_attach_attempted: false,
        current_cover_path: None,
        fallback_cover_rgba,
        current_cover_rgba: None,
        cached_blur_key: None,
        spin_speed_rpm: initial_spin_speed_rpm,
        tray,
        last_tray_tooltip: APP_TRAY_NAME.to_string(),
        last_tray_playing: false,
        library_db_path: data_dir.library_db(),
        queue_path: data_dir.queue_file(),
        stations_path: data_dir.stations_file(),
        covers_dir: data_dir.covers_dir(),
        output_devices,
        default_device_name,
        configured_device,
        device_refresh_rx: None,
        thumb_cache: HashMap::new(),
        thumb_pending: HashSet::new(),
        thumb_tx,
        thumb_rx,
        search_query: String::new(),
        list_options: ListOptions::default(),
        view_mode: 0,
        all_tracks: Vec::new(),
        all_albums: Vec::new(),
        all_playlists: Vec::new(),
        lossless_albums: HashSet::new(),
        favorite_ids: HashSet::new(),
        favorite_albums: HashSet::new(),
        favorite_tracks: Vec::new(),
        cached_queue_rows: Vec::new(),
        queue_window: (0, 0),
        queue_scroll_y: 0.0,
        cached_album_rows: Vec::new(),
        albums_window: (0, 0),
        albums_scroll_y: 0.0,
        cached_song_rows: Vec::new(),
        songs_window: (0, 0),
        songs_scroll_y: 0.0,
        cached_fav_rows: Vec::new(),
        favs_window: (0, 0),
        favs_scroll_y: 0.0,
        skins_dir: data_dir.user_skins_dir(),
        available_skins: discover_skins_from_dirs(&skin_search_dirs(&data_dir)),
        radio_builder: RadioBuilderState::default(),
        recent_stations_cache: Vec::new(),
        updater: UpdateController::new(&data_dir),
        restart_exe_on_exit: None,
    }));

    let window = MainWindow::new()?;
    apply_settings_to_ui(&window, &settings.borrow());
    apply_volume_to_ui(&window, &ui_state.borrow());
    {
        let mut st = ui_state.borrow_mut();
        st.updater.sync_to_ui(&window);
        apply_disc_skin_to_ui(&window, &st, settings.borrow().disc_skin.as_deref());
        sync_eq_to_ui(&window, &st.eq_settings, &settings.borrow());
        sync_output_devices_to_ui(&window, &st);
        start_output_devices_refresh(&mut st);
    }
    refresh_library_cache(&window, &db.borrow(), &mut ui_state.borrow_mut());
    if let Some(snap) = handover {
        apply_handover_to_ui(&window, &db.borrow(), &mut ui_state.borrow_mut(), snap);
    } else {
        let restored = PersistedQueue::load(&data_dir.queue_file())
            .ok()
            .flatten()
            .and_then(|pq| {
                let mut st = ui_state.borrow_mut();
                pq.restore_into_engine(&db.borrow(), &mut st.engine, false).ok()
            })
            .unwrap_or(false);
        if restored {
            let mut st = ui_state.borrow_mut();
            sync_playback_to_ui(&window, &mut st);
            refresh_active_view(&window, &mut st);
        } else {
            load_initial_queue(&window, &db.borrow(), &mut ui_state.borrow_mut());
        }
    }

    // 60fps animation timer: runs only while window is visible/unminimized AND either
    // disc spin (including smooth spin-up / coast-down inertia) or marquee needs frames.
    // anim_state = (last_tick, last_marquee_text, marquee_elapsed, current_spindle_rpm)
    let spin_timer = Rc::new(Timer::default());
    let anim_state = Rc::new(RefCell::new((Instant::now(), String::new(), 0.0_f64, 0.0_f64)));
    {
        let weak = window.as_weak();
        let settings = Rc::clone(&settings);
        let anim_state = Rc::clone(&anim_state);
        let timer_ref = Rc::clone(&spin_timer);
        spin_timer.start(TimerMode::Repeated, Duration::from_millis(16), move || {
            let Some(win) = weak.upgrade() else {
                timer_ref.stop();
                return;
            };

            let window_active = is_window_active_for_animation(&win);
            let spin_enabled = win.get_spin_enabled();
            let jewel_case_active = win.get_jewel_case_active();
            let playing = win.get_playing();

            let mut st = anim_state.borrow_mut();

            if !window_active || !spin_enabled || jewel_case_active {
                st.3 = 0.0;
                if win.get_disc_blur_live() {
                    win.set_disc_blur_live(false);
                }
                if (!spin_enabled || jewel_case_active) && win.get_disc_angle() != 0.0 {
                    win.set_disc_angle(0.0);
                }
            }

            let cur_hover = win.get_hover_info_text();
            let cur_effective = if !cur_hover.is_empty() {
                cur_hover
            } else {
                win.get_status_notice_text()
            };
            let overflow = if cur_effective.is_empty() {
                0.0
            } else {
                win.get_hover_marquee_overflow()
            };
            let marquee_overflowing = !cur_effective.is_empty() && overflow > 0.5;

            if !should_run_animation_timer(
                window_active,
                spin_enabled,
                jewel_case_active,
                playing,
                st.3,
                marquee_overflowing,
            ) {
                if !marquee_overflowing && win.get_hover_marquee_offset() != 0.0 {
                    win.set_hover_marquee_offset(0.0);
                }
                timer_ref.stop();
                return;
            }

            let now = Instant::now();
            let dt = now.duration_since(st.0).as_secs_f64().clamp(0.0, 0.1);
            st.0 = now;

            // 1. Disc rotation with smooth DC spindle motor spin-up & coast-down inertia
            if window_active && spin_enabled && !jewel_case_active {
                let target_rpm = if should_spin_disc(
                    window_active,
                    spin_enabled,
                    jewel_case_active,
                    playing,
                ) {
                    settings.borrow().effective_spin_speed_rpm()
                } else {
                    0.0
                };
                st.3 = step_spindle_rpm(st.3, target_rpm, dt);
                if st.3 > 0.0 {
                    let next = advance_disc_angle(win.get_disc_angle(), st.3, dt);
                    win.set_disc_angle(next);
                }
                let blur_live = st.3 > covers::MOTION_BLUR_MIN_RPM;
                if win.get_disc_blur_live() != blur_live {
                    win.set_disc_blur_live(blur_live);
                }
            }

            // 2. Second bottom bar ping-pong marquee (hover tooltip or live background scan status)
            if cur_effective.as_str() != st.1.as_str() {
                st.1.clear();
                st.1.push_str(cur_effective.as_str());
                st.2 = 0.0;
                if win.get_hover_marquee_offset() != 0.0 {
                    win.set_hover_marquee_offset(0.0);
                }
            } else if marquee_overflowing {
                st.2 += dt;
                let off = marquee_offset(
                    st.2,
                    overflow,
                    MARQUEE_SPEED_PX_PER_SEC,
                    MARQUEE_REST_SECS,
                );
                win.set_hover_marquee_offset(off);
            } else {
                st.2 = 0.0;
                if win.get_hover_marquee_offset() != 0.0 {
                    win.set_hover_marquee_offset(0.0);
                }
            }

            // Stop 60 FPS ticks immediately once coast-down hits 0 RPM and marquee is idle
            if !should_run_animation_timer(
                window_active,
                spin_enabled,
                jewel_case_active,
                playing,
                st.3,
                marquee_overflowing,
            ) {
                timer_ref.stop();
            }
        });
        // Start stopped; sync_timer wakes it only when visible/unminimized and actively animating.
        spin_timer.stop();
    }

    // Playback progress, gapless advance, watcher auto-rescan, live IPC, and async sync timer (50 ms)
    let sync_timer = Timer::default();
    {
        let weak = window.as_weak();
        let db = Rc::clone(&db);
        let settings = Rc::clone(&settings);
        let settings_path = settings_path.clone();
        let ui_state = Rc::clone(&ui_state);
        let spin_timer = Rc::clone(&spin_timer);
        let anim_state = Rc::clone(&anim_state);
        sync_timer.start(TimerMode::Repeated, Duration::from_millis(50), move || {
            let Some(win) = weak.upgrade() else { return };
            let mut st = ui_state.borrow_mut();
            drain_ipc_requests(
                &win,
                &db.borrow(),
                &mut settings.borrow_mut(),
                &settings_path,
                &mut st,
            );
            drain_media_commands(&win, &mut settings.borrow_mut(), &settings_path, &mut st);
            ensure_taskbar_toolbar(&win, &mut st);
            drain_taskbar_commands(&win, &mut st);
            poll_library_watcher(&win, &db.borrow(), &mut st);
            drain_ready_output_devices(&win, &mut st);
            drain_ready_thumbs(&win, &mut st);
            st.updater.poll(&win);
            sync_playback_to_ui(&win, &mut st);

            let window_active = is_window_active_for_animation(&win);
            let spin_enabled = win.get_spin_enabled();
            let jewel_case_active = win.get_jewel_case_active();
            let playing = win.get_playing();
            if !window_active || !spin_enabled || jewel_case_active {
                anim_state.borrow_mut().3 = 0.0;
                if win.get_disc_blur_live() {
                    win.set_disc_blur_live(false);
                }
                if (!spin_enabled || jewel_case_active) && win.get_disc_angle() != 0.0 {
                    win.set_disc_angle(0.0);
                }
            }
            let has_marquee_text = !win.get_hover_info_text().is_empty()
                || !win.get_status_notice_text().is_empty();
            let marquee_overflowing = has_marquee_text && win.get_hover_marquee_overflow() > 0.5;
            if !marquee_overflowing && win.get_hover_marquee_offset() != 0.0 {
                win.set_hover_marquee_offset(0.0);
            }
            let current_rpm = anim_state.borrow().3;
            if should_run_animation_timer(
                window_active,
                spin_enabled,
                jewel_case_active,
                playing,
                current_rpm,
                marquee_overflowing,
            ) {
                if !spin_timer.running() {
                    anim_state.borrow_mut().0 = Instant::now();
                    spin_timer.restart();
                }
            } else if spin_timer.running() {
                spin_timer.stop();
            }
        });
    }

    // Window controls
    {
        let weak = window.as_weak();
        let ui_state = Rc::clone(&ui_state);
        window.on_window_close(move || {
            let mut st = ui_state.borrow_mut();
            save_persisted_queue(&mut st);
            st.engine.stop();
            if let Some(t) = &st.tray {
                let _ = t.hide();
            }
            if let Some(win) = weak.upgrade() {
                let _ = win.hide();
            }
            let _ = slint::quit_event_loop();
        });
    }

    // Ensure OS close (Alt+F4 / taskbar close) also hides tray and exits the event loop cleanly
    {
        let ui_state = Rc::clone(&ui_state);
        window.window().on_close_requested(move || {
            let mut st = ui_state.borrow_mut();
            save_persisted_queue(&mut st);
            st.engine.stop();
            if let Some(t) = &st.tray {
                let _ = t.hide();
            }
            let _ = slint::quit_event_loop();
            slint::CloseRequestResponse::HideWindow
        });
    }

    // System tray callbacks (left-click & Play/Pause, Next, Previous, Show Window, Quit)
    if let Some(tray_weak) = ui_state.borrow().tray.as_ref().map(|t| t.as_weak()) {
        if let Some(t) = tray_weak.upgrade() {
            {
                let weak = window.as_weak();
                let ui_state = Rc::clone(&ui_state);
                t.on_toggle_play(move || {
                    let mut st = ui_state.borrow_mut();
                    let _ = st.engine.toggle_play();
                    if let Some(win) = weak.upgrade() {
                        sync_playback_to_ui(&win, &mut st);
                    }
                });
            }
            {
                let weak = window.as_weak();
                let ui_state = Rc::clone(&ui_state);
                t.on_next_track(move || {
                    let mut st = ui_state.borrow_mut();
                    let _ = st.engine.next();
                    if let Some(win) = weak.upgrade() {
                        sync_playback_to_ui(&win, &mut st);
                    }
                });
            }
            {
                let weak = window.as_weak();
                let ui_state = Rc::clone(&ui_state);
                t.on_prev_track(move || {
                    let mut st = ui_state.borrow_mut();
                    let _ = st.engine.prev();
                    if let Some(win) = weak.upgrade() {
                        sync_playback_to_ui(&win, &mut st);
                    }
                });
            }
            {
                let weak = window.as_weak();
                t.on_show_window(move || {
                    if let Some(win) = weak.upgrade() {
                        win.window().set_minimized(false);
                        let _ = win.show();
                        win.window().with_winit_window(|w| {
                            w.focus_window();
                        });
                    }
                });
            }
            {
                let weak = window.as_weak();
                let ui_state = Rc::clone(&ui_state);
                t.on_quit_app(move || {
                    let mut st = ui_state.borrow_mut();
                    save_persisted_queue(&mut st);
                    st.engine.stop();
                    if let Some(tray) = &st.tray {
                        let _ = tray.hide();
                    }
                    if let Some(win) = weak.upgrade() {
                        let _ = win.hide();
                    }
                    let _ = slint::quit_event_loop();
                });
            }
        }
    }
    {
        let weak = window.as_weak();
        let spin_timer = Rc::clone(&spin_timer);
        let anim_state = Rc::clone(&anim_state);
        window.on_window_minimize(move || {
            anim_state.borrow_mut().3 = 0.0;
            spin_timer.stop();
            if let Some(win) = weak.upgrade() {
                win.set_disc_blur_live(false);
                win.window().set_minimized(true);
            }
        });
    }
    {
        let weak = window.as_weak();
        window.on_window_drag(move || {
            if let Some(win) = weak.upgrade() {
                let _ = win.window().with_winit_window(|w| {
                    w.focus_window();
                    let _ = w.drag_window();
                });
            }
        });
    }

    wire_window_callbacks(&window, &db, &settings, &ui_state, &data_dir, &settings_path);

    {
        let weak = window.as_weak();
        let ui_state = Rc::clone(&ui_state);
        Timer::single_shot(Duration::ZERO, move || {
            if let Some(win) = weak.upgrade() {
                let mut st = ui_state.borrow_mut();
                ensure_taskbar_toolbar(&win, &mut st);
            }
        });
    }

    if settings.borrow().check_updates_at_startup
        && !is_auto_update_disabled_env(|k| std::env::var(k).ok())
    {
        let weak = window.as_weak();
        let ui_state = Rc::clone(&ui_state);
        Timer::single_shot(Duration::from_millis(800), move || {
            if let Some(win) = weak.upgrade() {
                let mut st = ui_state.borrow_mut();
                st.updater.start_check(&win, false);
            }
        });
    }

    window.run()?;
    let restart_exe = {
        let mut st = ui_state.borrow_mut();
        save_persisted_queue(&mut st);
        st.engine.stop();
        st.taskbar_toolbar = None;
        st.tray = None;
        st.restart_exe_on_exit.take()
    };
    drop(_ipc_server);
    drop(_tray_lock);
    if let Some(exe_path) = restart_exe {
        if let Err(err) = spawn_restarted_app(&exe_path, std::env::args_os().skip(1)) {
            eprintln!("warning: failed to restart updated MusicSpinNano: {err}");
        }
    }
    Ok(())
}

fn wire_window_callbacks(
    window: &MainWindow,
    db: &Rc<RefCell<LibraryDb>>,
    settings: &Rc<RefCell<AppSettings>>,
    ui_state: &Rc<RefCell<UiState>>,
    data_dir: &DataDirectory,
    settings_path: &PathBuf,
) {
    // Transport controls
    {
        let weak = window.as_weak();
        let ui_state = Rc::clone(&ui_state);
        window.on_toggle_play(move || {
            let Some(win) = weak.upgrade() else { return };
            let mut st = ui_state.borrow_mut();
            let _ = st.engine.toggle_play();
            sync_playback_to_ui(&win, &mut st);
        });
    }
    {
        let weak = window.as_weak();
        let ui_state = Rc::clone(&ui_state);
        window.on_prev_track(move || {
            let Some(win) = weak.upgrade() else { return };
            let mut st = ui_state.borrow_mut();
            let _ = st.engine.prev();
            sync_playback_to_ui(&win, &mut st);
        });
    }
    {
        let weak = window.as_weak();
        let ui_state = Rc::clone(&ui_state);
        window.on_next_track(move || {
            let Some(win) = weak.upgrade() else { return };
            let mut st = ui_state.borrow_mut();
            let _ = st.engine.next();
            sync_playback_to_ui(&win, &mut st);
        });
    }
    {
        let weak = window.as_weak();
        let ui_state = Rc::clone(&ui_state);
        window.on_seek_fraction(move |frac| {
            let Some(win) = weak.upgrade() else { return };
            let mut st = ui_state.borrow_mut();
            let dur = st.engine.status().duration_seconds;
            if dur > 0.0 {
                let target = f64::from(frac.clamp(0.0, 1.0)) * dur;
                let _ = st.engine.seek(target);
                sync_playback_to_ui(&win, &mut st);
            }
        });
    }
    {
        let weak = window.as_weak();
        let ui_state = Rc::clone(&ui_state);
        window.on_seek_by(move |delta_secs| {
            let Some(win) = weak.upgrade() else { return };
            let mut st = ui_state.borrow_mut();
            let status = st.engine.status();
            if status.duration_seconds > 0.0 {
                let target = (status.position_seconds + f64::from(delta_secs))
                    .clamp(0.0, status.duration_seconds);
                let _ = st.engine.seek(target);
                sync_playback_to_ui(&win, &mut st);
            }
        });
    }
    {
        let weak = window.as_weak();
        let ui_state = Rc::clone(&ui_state);
        window.on_seek_typed(move |expr| {
            let Some(win) = weak.upgrade() else { return };
            let mut st = ui_state.borrow_mut();
            if st.engine.seek_syntax(expr.as_str()).is_ok() {
                sync_playback_to_ui(&win, &mut st);
            }
        });
    }
    {
        let weak = window.as_weak();
        let ui_state = Rc::clone(&ui_state);
        let settings = Rc::clone(&settings);
        let path = settings_path.clone();
        window.on_toggle_mute(move || {
            let Some(win) = weak.upgrade() else { return };
            let mut st = ui_state.borrow_mut();
            if st.volume_pct <= 0.0 {
                st.volume_pct = UNMUTE_LEVEL_PCT;
                st.muted = false;
            } else {
                st.muted = !st.muted;
            }
            apply_volume_and_save(&win, &mut st, &mut settings.borrow_mut(), &path);
        });
    }
    {
        let weak = window.as_weak();
        let ui_state = Rc::clone(&ui_state);
        let settings = Rc::clone(&settings);
        let path = settings_path.clone();
        window.on_set_volume_fraction(move |frac| {
            let Some(win) = weak.upgrade() else { return };
            let mut st = ui_state.borrow_mut();
            st.volume_pct = bar_fraction_to_volume_pct(frac, st.volume_in_db);
            st.muted = false;
            apply_volume_and_save(&win, &mut st, &mut settings.borrow_mut(), &path);
        });
    }
    {
        let weak = window.as_weak();
        let ui_state = Rc::clone(&ui_state);
        let settings = Rc::clone(&settings);
        let path = settings_path.clone();
        window.on_step_volume(move |delta| {
            let Some(win) = weak.upgrade() else { return };
            let mut st = ui_state.borrow_mut();
            st.volume_pct = step_volume_pct(st.volume_pct, f64::from(delta), st.volume_in_db);
            st.muted = false;
            apply_volume_and_save(&win, &mut st, &mut settings.borrow_mut(), &path);
        });
    }
    {
        let weak = window.as_weak();
        let ui_state = Rc::clone(&ui_state);
        let settings = Rc::clone(&settings);
        let path = settings_path.clone();
        window.on_set_volume_typed(move |text| {
            let Some(win) = weak.upgrade() else { return };
            let mut st = ui_state.borrow_mut();
            if let Some(pct) = parse_typed_volume(text.as_str(), st.volume_pct, st.volume_in_db) {
                st.volume_pct = pct;
                st.muted = false;
                apply_volume_and_save(&win, &mut st, &mut settings.borrow_mut(), &path);
            }
        });
    }
    {
        let weak = window.as_weak();
        let ui_state = Rc::clone(&ui_state);
        let settings = Rc::clone(&settings);
        let path = settings_path.clone();
        window.on_cycle_repeat(move || {
            let Some(win) = weak.upgrade() else { return };
            let mut st = ui_state.borrow_mut();
            let next = next_repeat_mode(st.repeat_mode);
            st.repeat_mode = next;
            st.engine.set_repeat(next);
            win.set_repeat_mode(repeat_mode_to_int(next));
            settings.borrow_mut().repeat = next.as_str().to_string();
            let _ = settings.borrow().save(&path);
            sync_playback_to_ui(&win, &mut st);
        });
    }
    {
        let weak = window.as_weak();
        let ui_state = Rc::clone(&ui_state);
        let settings = Rc::clone(&settings);
        let path = settings_path.clone();
        window.on_toggle_shuffle(move || {
            if let Some(win) = weak.upgrade() {
                let next = !win.get_shuffle();
                win.set_shuffle(next);
                ui_state.borrow_mut().engine.set_shuffle(next);
                settings.borrow_mut().shuffle = next;
                let _ = settings.borrow().save(&path);
            }
        });
    }
    {
        let weak = window.as_weak();
        let ui_state = Rc::clone(&ui_state);
        let settings = Rc::clone(&settings);
        let path = settings_path.clone();
        window.on_toggle_exclusive(move || {
            if let Some(win) = weak.upgrade() {
                let next = !win.get_exclusive_mode();
                win.set_exclusive_mode(next);
                let mut st = ui_state.borrow_mut();
                let _ = st.engine.set_exclusive(next);
                sync_playback_to_ui(&win, &mut st);
                settings.borrow_mut().exclusive_mode = next;
                let _ = settings.borrow().save(&path);
            }
        });
    }
    {
        let weak = window.as_weak();
        window.on_toggle_queue(move || {
            if let Some(win) = weak.upgrade() {
                let open = !win.get_queue_open();
                win.set_queue_open(open);
                win.window()
                    .set_size(LogicalSize::new(if open { EXPANDED_W } else { COMPACT_W }, WINDOW_H));
            }
        });
    }

    // Search bar & Filter / Sort / Group
    {
        let weak = window.as_weak();
        let ui_state = Rc::clone(&ui_state);
        window.on_search_changed(move |query| {
            let Some(win) = weak.upgrade() else { return };
            let mut st = ui_state.borrow_mut();
            st.search_query = query.to_string();
            reset_list_scrolls(&win, &mut st);
            refresh_active_view(&win, &mut st);
        });
    }
    {
        let weak = window.as_weak();
        let ui_state = Rc::clone(&ui_state);
        window.on_filter_changed(move || {
            let Some(win) = weak.upgrade() else { return };
            let mut st = ui_state.borrow_mut();
            st.list_options = ListOptions {
                sort_by: win.get_sort_by(),
                sort_desc: win.get_sort_desc(),
                group_by: win.get_group_by(),
                filter_mode: win.get_filter_mode(),
            };
            reset_list_scrolls(&win, &mut st);
            refresh_active_view(&win, &mut st);
        });
    }
    {
        let weak = window.as_weak();
        let ui_state = Rc::clone(&ui_state);
        window.on_viewport_scrolled(move |mode, scroll_y_px| {
            let Some(win) = weak.upgrade() else { return };
            let mut st = ui_state.borrow_mut();
            let y = scroll_y_px.max(0.0);
            match mode {
                0 | 5 => {
                    st.queue_scroll_y = y;
                    push_queue_window(&win, &mut st, false);
                }
                1 => {
                    st.albums_scroll_y = y;
                    push_album_window(&win, &mut st, false);
                }
                2 => {
                    st.songs_scroll_y = y;
                    push_songs_window(&win, &mut st, false);
                }
                4 => {
                    st.favs_scroll_y = y;
                    push_favorites_window(&win, &mut st, false);
                }
                _ => {}
            }
        });
    }

    // View tabs (0=Queue, 1=Albums, 2=AllSongs, 3=Playlists, 4=Favorites, 5=Radio)
    {
        let weak = window.as_weak();
        let db = Rc::clone(&db);
        let ui_state = Rc::clone(&ui_state);
        window.on_select_view_mode(move |mode| {
            let Some(win) = weak.upgrade() else { return };
            switch_view_mode(&win, &db.borrow(), &mut ui_state.borrow_mut(), mode);
        });
    }

    // Queue actions
    {
        let weak = window.as_weak();
        let ui_state = Rc::clone(&ui_state);
        window.on_select_queue_track(move |idx| {
            let Some(win) = weak.upgrade() else { return };
            let mut st = ui_state.borrow_mut();
            if idx >= 0 && st.engine.select_index(idx as usize, true).is_ok() {
                save_persisted_queue(&mut st);
                sync_playback_to_ui(&win, &mut st);
                refresh_active_view(&win, &mut st);
            }
        });
    }
    {
        let weak = window.as_weak();
        let ui_state = Rc::clone(&ui_state);
        window.on_remove_queue_track(move |idx| {
            let Some(win) = weak.upgrade() else { return };
            let mut st = ui_state.borrow_mut();
            if idx >= 0 && st.engine.remove_queue_index(idx as usize).is_ok() {
                save_persisted_queue(&mut st);
                st.last_queue_sig = (usize::MAX, None, false);
                sync_playback_to_ui(&win, &mut st);
                refresh_active_view(&win, &mut st);
            }
        });
    }
    {
        let weak = window.as_weak();
        let ui_state = Rc::clone(&ui_state);
        window.on_move_queue_track(move |from, to| {
            let Some(win) = weak.upgrade() else { return };
            let mut st = ui_state.borrow_mut();
            if from >= 0
                && to >= 0
                && st.engine.move_queue_index(from as usize, to as usize).is_ok()
            {
                save_persisted_queue(&mut st);
                st.last_queue_sig = (usize::MAX, None, false);
                sync_playback_to_ui(&win, &mut st);
                refresh_active_view(&win, &mut st);
            }
        });
    }
    {
        let weak = window.as_weak();
        let ui_state = Rc::clone(&ui_state);
        window.on_clear_queue(move || {
            let Some(win) = weak.upgrade() else { return };
            let mut st = ui_state.borrow_mut();
            st.engine.clear_queue();
            st.last_track_id = None;
            st.last_queue_sig = (usize::MAX, None, false);
            apply_empty_deck(&win, &st);
            refresh_active_view(&win, &mut st);
        });
    }
    {
        let weak = window.as_weak();
        let db = Rc::clone(&db);
        let ui_state = Rc::clone(&ui_state);
        window.on_save_queue_as_playlist(move |name| {
            let Some(win) = weak.upgrade() else { return };
            let mut st = ui_state.borrow_mut();
            let tracks: Vec<TrackRecord> = st
                .engine
                .visible_queue()
                .into_iter()
                .map(|(t, _)| t)
                .collect();
            if tracks.is_empty() {
                return;
            }
            if db
                .borrow()
                .save_queue_as_playlist(name.as_str(), &tracks)
                .is_ok()
            {
                st.all_playlists = db.borrow().list_playlists().unwrap_or_default();
                refresh_active_view(&win, &mut st);
            }
        });
    }

    // Album actions
    {
        let weak = window.as_weak();
        let db = Rc::clone(&db);
        let ui_state = Rc::clone(&ui_state);
        window.on_play_album(move |album_id| {
            let Some(win) = weak.upgrade() else { return };
            let Ok(tracks) = db.borrow().list_album_tracks(album_id.as_str()) else {
                return;
            };
            if tracks.is_empty() {
                return;
            }
            let mut st = ui_state.borrow_mut();
            let _ = st.engine.load_queue(tracks, 0, true);
            save_persisted_queue(&mut st);
            sync_playback_to_ui(&win, &mut st);
            refresh_active_view(&win, &mut st);
            let open_album = win.get_selected_album_id().to_string();
            if !open_album.is_empty() {
                refresh_album_detail_ui(&win, &db.borrow(), &st, &open_album);
            }
        });
    }
    {
        let weak = window.as_weak();
        let db = Rc::clone(&db);
        let ui_state = Rc::clone(&ui_state);
        window.on_add_album_to_queue(move |album_id| {
            let Some(win) = weak.upgrade() else { return };
            let Ok(tracks) = db.borrow().list_album_tracks(album_id.as_str()) else {
                return;
            };
            let mut st = ui_state.borrow_mut();
            let _ = st.engine.append_tracks(tracks);
            sync_playback_to_ui(&win, &mut st);
            refresh_active_view(&win, &mut st);
        });
    }

    // Song & Favorites actions
    {
        let weak = window.as_weak();
        let db = Rc::clone(&db);
        let ui_state = Rc::clone(&ui_state);
        window.on_play_song(move |track_id| {
            let Some(win) = weak.upgrade() else { return };
            let mut st = ui_state.borrow_mut();
            if st.view_mode == 1 {
                let selected_album_id = win.get_selected_album_id().to_string();
                let track = if !selected_album_id.is_empty() {
                    db.borrow()
                        .list_album_tracks(&selected_album_id)
                        .ok()
                        .and_then(|tracks| tracks.into_iter().find(|t| t.id == track_id.as_str()))
                } else {
                    None
                }
                .or_else(|| {
                    st.all_tracks
                        .iter()
                        .find(|t| t.id == track_id.as_str())
                        .cloned()
                });
                if let Some(track) = track {
                    let _ = st.engine.load_queue(vec![track], 0, true);
                    save_persisted_queue(&mut st);
                    sync_playback_to_ui(&win, &mut st);
                    refresh_active_view(&win, &mut st);
                    if !selected_album_id.is_empty() {
                        refresh_album_detail_ui(&win, &db.borrow(), &st, &selected_album_id);
                    }
                }
                return;
            }
            let source_list: Vec<TrackRecord> = if st.view_mode == 4 {
                prepare_tracks(
                    &st.favorite_tracks,
                    &st.search_query,
                    st.list_options,
                    &st.favorite_ids,
                )
            } else {
                prepare_tracks(
                    &st.all_tracks,
                    &st.search_query,
                    st.list_options,
                    &st.favorite_ids,
                )
            };
            if let Some(pos) = source_list.iter().position(|t| t.id == track_id.as_str()) {
                let _ = st.engine.load_queue(source_list, pos, true);
                save_persisted_queue(&mut st);
                sync_playback_to_ui(&win, &mut st);
                refresh_active_view(&win, &mut st);
            }
        });
    }
    {
        let weak = window.as_weak();
        let ui_state = Rc::clone(&ui_state);
        window.on_add_song_to_queue(move |track_id| {
            let Some(win) = weak.upgrade() else { return };
            let mut st = ui_state.borrow_mut();
            if let Some(track) = st
                .all_tracks
                .iter()
                .find(|t| t.id == track_id.as_str())
                .cloned()
            {
                let _ = st.engine.append_tracks(vec![track]);
                sync_playback_to_ui(&win, &mut st);
                refresh_active_view(&win, &mut st);
            }
        });
    }
    {
        let weak = window.as_weak();
        let db = Rc::clone(&db);
        let ui_state = Rc::clone(&ui_state);
        window.on_toggle_favorite(move |track_id| {
            let Some(win) = weak.upgrade() else { return };
            if db.borrow().toggle_favorite(track_id.as_str()).is_ok() {
                let mut st = ui_state.borrow_mut();
                refresh_favorites_cache(&win, &db.borrow(), &mut st);
                refresh_active_view(&win, &mut st);
                let open_pl = win.get_selected_playlist_id().to_string();
                if !open_pl.is_empty() {
                    refresh_playlist_detail_ui(&win, &db.borrow(), &st, &open_pl);
                }
                let open_album = win.get_selected_album_id().to_string();
                if !open_album.is_empty() {
                    refresh_album_detail_ui(&win, &db.borrow(), &st, &open_album);
                }
            }
        });
    }

    // Playlist actions & drill-down
    {
        let weak = window.as_weak();
        let db = Rc::clone(&db);
        let ui_state = Rc::clone(&ui_state);
        window.on_open_playlist(move |playlist_id| {
            let Some(win) = weak.upgrade() else { return };
            let st = ui_state.borrow();
            refresh_playlist_detail_ui(&win, &db.borrow(), &st, playlist_id.as_str());
        });
    }
    {
        let weak = window.as_weak();
        window.on_close_playlist(move || {
            if let Some(win) = weak.upgrade() {
                win.set_selected_playlist_id(SharedString::new());
            }
        });
    }
    {
        let weak = window.as_weak();
        let db = Rc::clone(&db);
        let ui_state = Rc::clone(&ui_state);
        window.on_play_playlist(move |playlist_id| {
            let Some(win) = weak.upgrade() else { return };
            let Ok(tracks) = db.borrow().list_playlist_tracks(playlist_id.as_str()) else {
                return;
            };
            if tracks.is_empty() {
                return;
            }
            let mut st = ui_state.borrow_mut();
            let _ = st.engine.load_queue(tracks, 0, true);
            save_persisted_queue(&mut st);
            sync_playback_to_ui(&win, &mut st);
            refresh_active_view(&win, &mut st);
            let open_pl = win.get_selected_playlist_id().to_string();
            if !open_pl.is_empty() {
                refresh_playlist_detail_ui(&win, &db.borrow(), &st, &open_pl);
            }
        });
    }
    {
        let weak = window.as_weak();
        let db = Rc::clone(&db);
        let ui_state = Rc::clone(&ui_state);
        window.on_play_playlist_track(move |playlist_id, start_idx| {
            let Some(win) = weak.upgrade() else { return };
            let Ok(tracks) = db.borrow().list_playlist_tracks(playlist_id.as_str()) else {
                return;
            };
            if tracks.is_empty() {
                return;
            }
            let idx = (start_idx.max(0) as usize).min(tracks.len() - 1);
            let mut st = ui_state.borrow_mut();
            let _ = st.engine.load_queue(tracks, idx, true);
            save_persisted_queue(&mut st);
            sync_playback_to_ui(&win, &mut st);
            refresh_active_view(&win, &mut st);
            refresh_playlist_detail_ui(&win, &db.borrow(), &st, playlist_id.as_str());
        });
    }
    {
        let weak = window.as_weak();
        let db = Rc::clone(&db);
        let ui_state = Rc::clone(&ui_state);
        window.on_move_playlist_track(move |playlist_id, from_idx, to_idx| {
            let Some(win) = weak.upgrade() else { return };
            if from_idx < 0 || to_idx < 0 {
                return;
            }
            let moved = move_playlist_track_by_visual_index(
                &db.borrow(),
                playlist_id.as_str(),
                from_idx as usize,
                to_idx as usize,
            );
            if moved {
                let mut st = ui_state.borrow_mut();
                refresh_library_cache(&win, &db.borrow(), &mut st);
                refresh_active_view(&win, &mut st);
                refresh_playlist_detail_ui(&win, &db.borrow(), &st, playlist_id.as_str());
            }
        });
    }
    {
        let weak = window.as_weak();
        let db = Rc::clone(&db);
        let ui_state = Rc::clone(&ui_state);
        window.on_remove_playlist_track(move |playlist_id, entry_pos| {
            let Some(win) = weak.upgrade() else { return };
            if entry_pos < 0 {
                return;
            }
            if db
                .borrow()
                .remove_playlist_entry(playlist_id.as_str(), entry_pos as usize)
                .unwrap_or(false)
            {
                let mut st = ui_state.borrow_mut();
                refresh_library_cache(&win, &db.borrow(), &mut st);
                refresh_active_view(&win, &mut st);
                refresh_playlist_detail_ui(&win, &db.borrow(), &st, playlist_id.as_str());
            }
        });
    }
    {
        let weak = window.as_weak();
        let db = Rc::clone(&db);
        let ui_state = Rc::clone(&ui_state);
        window.on_add_playlist_to_queue(move |playlist_id| {
            let Some(win) = weak.upgrade() else { return };
            let Ok(tracks) = db.borrow().list_playlist_tracks(playlist_id.as_str()) else {
                return;
            };
            let mut st = ui_state.borrow_mut();
            let _ = st.engine.append_tracks(tracks);
            save_persisted_queue(&mut st);
            sync_playback_to_ui(&win, &mut st);
            refresh_active_view(&win, &mut st);
        });
    }
    {
        let weak = window.as_weak();
        let db = Rc::clone(&db);
        let ui_state = Rc::clone(&ui_state);
        window.on_delete_playlist(move |playlist_id| {
            let Some(win) = weak.upgrade() else { return };
            if db.borrow().delete_playlist(playlist_id.as_str()).unwrap_or(false) {
                if win.get_selected_playlist_id().as_str() == playlist_id.as_str() {
                    win.set_selected_playlist_id(SharedString::new());
                }
                let mut st = ui_state.borrow_mut();
                refresh_library_cache(&win, &db.borrow(), &mut st);
                refresh_active_view(&win, &mut st);
            }
        });
    }
    {
        let weak = window.as_weak();
        let db = Rc::clone(&db);
        let ui_state = Rc::clone(&ui_state);
        window.on_import_playlist(move || {
            let Some(win) = weak.upgrade() else { return };
            let Some(file) = rfd::FileDialog::new()
                .add_filter("Playlists", &["m3u8", "m3u", "pls"])
                .pick_file()
            else {
                return;
            };
            if import_playlist_file(&db.borrow(), &file, None, true).is_ok() {
                let mut st = ui_state.borrow_mut();
                refresh_library_cache(&win, &db.borrow(), &mut st);
                refresh_active_view(&win, &mut st);
            }
        });
    }
    {
        let db = Rc::clone(&db);
        window.on_export_playlist(move |playlist_id| {
            let Ok(Some(pl)) = db.borrow().find_playlist(playlist_id.as_str()) else {
                return;
            };
            let Some(dest) = rfd::FileDialog::new()
                .set_file_name(format!("{}.m3u8", pl.name))
                .add_filter("M3U8 Playlist", &["m3u8"])
                .add_filter("PLS Playlist", &["pls"])
                .save_file()
            else {
                return;
            };
            let _ = export_playlist_file(&db.borrow(), &pl.id, &dest, None, false, true);
        });
    }

    // Album drill-down callbacks
    {
        let weak = window.as_weak();
        let db = Rc::clone(&db);
        let ui_state = Rc::clone(&ui_state);
        window.on_open_album(move |album_id| {
            let Some(win) = weak.upgrade() else { return };
            let st = ui_state.borrow();
            refresh_album_detail_ui(&win, &db.borrow(), &st, album_id.as_str());
        });
    }
    {
        let weak = window.as_weak();
        window.on_close_album(move || {
            if let Some(win) = weak.upgrade() {
                win.set_selected_album_id(SharedString::new());
            }
        });
    }

    // Radio
    {
        let weak = window.as_weak();
        let ui_state = Rc::clone(&ui_state);
        window.on_end_radio(move || {
            let Some(win) = weak.upgrade() else { return };
            win.set_radio_on_air(false);
            let mut st = ui_state.borrow_mut();
            st.engine.end_radio();
            save_persisted_queue(&mut st);
            sync_stations_to_ui(&win, &mut st);
            sync_radio_builder_to_ui(&win, &mut st);
            sync_playback_to_ui(&win, &mut st);
            refresh_active_view(&win, &mut st);
        });
    }
    {
        let weak = window.as_weak();
        let ui_state = Rc::clone(&ui_state);
        window.on_radio_query_edited(move |query| {
            let Some(win) = weak.upgrade() else { return };
            let mut st = ui_state.borrow_mut();
            st.radio_builder.set_draft(query.to_string());
            sync_radio_builder_to_ui(&win, &mut st);
        });
    }
    {
        let weak = window.as_weak();
        let db = Rc::clone(&db);
        let ui_state = Rc::clone(&ui_state);
        window.on_commit_radio_query(move || {
            let Some(win) = weak.upgrade() else { return };
            let mut st = ui_state.borrow_mut();
            match st.radio_builder.commit_draft() {
                Ok(true) => {
                    win.set_radio_filter_query(SharedString::new());
                    sync_radio_builder_to_ui(&win, &mut st);
                }
                Ok(false) => {
                    // Empty input: pressing Enter starts radio if pool is non-empty
                    let preview = st.radio_builder.preview();
                    if preview.draft_error.is_none() {
                        start_radio_with_filter(&win, &db.borrow(), &mut st, preview.filter);
                    }
                }
                Err(_) => {
                    sync_radio_builder_to_ui(&win, &mut st);
                }
            }
        });
    }
    {
        let weak = window.as_weak();
        let ui_state = Rc::clone(&ui_state);
        window.on_pick_radio_suggestion(move |idx, force_exclude| {
            let Some(win) = weak.upgrade() else { return };
            let mut st = ui_state.borrow_mut();
            if idx >= 0 && st.radio_builder.pick_suggestion(idx as usize, force_exclude) {
                win.set_radio_filter_query(SharedString::new());
                sync_radio_builder_to_ui(&win, &mut st);
            }
        });
    }
    {
        let weak = window.as_weak();
        let ui_state = Rc::clone(&ui_state);
        window.on_step_radio_suggestion(move |delta| {
            let Some(win) = weak.upgrade() else { return };
            let mut st = ui_state.borrow_mut();
            st.radio_builder.step_suggestion(delta);
            win.set_radio_suggestion_index(
                st.radio_builder
                    .selected_suggestion
                    .map(|i| i as i32)
                    .unwrap_or(-1),
            );
        });
    }
    {
        let weak = window.as_weak();
        let ui_state = Rc::clone(&ui_state);
        window.on_dismiss_radio_suggestions(move || {
            let Some(win) = weak.upgrade() else { return };
            let mut st = ui_state.borrow_mut();
            st.radio_builder.dismiss_suggestions();
            sync_radio_builder_to_ui(&win, &mut st);
        });
    }
    {
        let weak = window.as_weak();
        let ui_state = Rc::clone(&ui_state);
        window.on_toggle_radio_facet(move |facet_id| {
            let Some(win) = weak.upgrade() else { return };
            let mut st = ui_state.borrow_mut();
            st.radio_builder.toggle_facet(facet_id);
            sync_radio_builder_to_ui(&win, &mut st);
        });
    }
    {
        let weak = window.as_weak();
        let ui_state = Rc::clone(&ui_state);
        window.on_toggle_radio_chip(move |idx| {
            let Some(win) = weak.upgrade() else { return };
            let mut st = ui_state.borrow_mut();
            if idx >= 0 {
                st.radio_builder.toggle_chip(idx as usize);
                sync_radio_builder_to_ui(&win, &mut st);
            }
        });
    }
    {
        let weak = window.as_weak();
        let ui_state = Rc::clone(&ui_state);
        window.on_remove_radio_chip(move |idx| {
            let Some(win) = weak.upgrade() else { return };
            let mut st = ui_state.borrow_mut();
            if idx >= 0 {
                st.radio_builder.remove_chip(idx as usize);
                sync_radio_builder_to_ui(&win, &mut st);
            }
        });
    }
    {
        let weak = window.as_weak();
        let ui_state = Rc::clone(&ui_state);
        window.on_clear_radio_filters(move || {
            let Some(win) = weak.upgrade() else { return };
            let mut st = ui_state.borrow_mut();
            st.radio_builder.clear();
            win.set_radio_filter_query(SharedString::new());
            win.set_radio_save_open(false);
            sync_radio_builder_to_ui(&win, &mut st);
        });
    }
    {
        let weak = window.as_weak();
        let ui_state = Rc::clone(&ui_state);
        window.on_toggle_radio_flag(move |flag_id| {
            let Some(win) = weak.upgrade() else { return };
            let mut st = ui_state.borrow_mut();
            st.radio_builder.toggle_flag(flag_id);
            sync_radio_builder_to_ui(&win, &mut st);
        });
    }
    {
        let weak = window.as_weak();
        let db = Rc::clone(&db);
        let ui_state = Rc::clone(&ui_state);
        window.on_start_custom_radio(move || {
            let Some(win) = weak.upgrade() else { return };
            let mut st = ui_state.borrow_mut();
            let preview = st.radio_builder.preview();
            if preview.draft_error.is_some() {
                sync_radio_builder_to_ui(&win, &mut st);
                return;
            }
            if preview.draft_token.is_some() {
                let _ = st.radio_builder.commit_draft();
                win.set_radio_filter_query(SharedString::new());
            }
            st.radio_builder.dismiss_suggestions();
            sync_radio_builder_to_ui(&win, &mut st);
            start_radio_with_filter(&win, &db.borrow(), &mut st, preview.filter);
        });
    }
    {
        let weak = window.as_weak();
        let ui_state = Rc::clone(&ui_state);
        window.on_prepare_save_station(move || {
            let Some(win) = weak.upgrade() else { return };
            let mut st = ui_state.borrow_mut();
            let preview = st.radio_builder.preview();
            if preview.draft_error.is_some() {
                return;
            }
            st.radio_builder.dismiss_suggestions();
            sync_radio_builder_to_ui(&win, &mut st);
            win.set_radio_save_name(SharedString::from(preview.filter.describe()));
            win.set_radio_save_open(true);
        });
    }
    {
        let weak = window.as_weak();
        let ui_state = Rc::clone(&ui_state);
        window.on_save_custom_station(move |station_name| {
            let Some(win) = weak.upgrade() else { return };
            let mut st = ui_state.borrow_mut();
            let preview = st.radio_builder.preview();
            if preview.draft_error.is_some() {
                return;
            }
            let name = {
                let trimmed = station_name.trim();
                if !trimmed.is_empty() {
                    trimmed.to_string()
                } else {
                    preview.filter.describe()
                }
            };
            if let Ok(mut stations) = StationsFile::load(&st.stations_path) {
                if stations.save_station(name.clone(), preview.filter, true).is_ok() {
                    let _ = stations.save(&st.stations_path);
                    sync_stations_to_ui(&win, &mut st);
                    win.set_radio_stations_tab(0);
                    set_status_notice(
                        &win,
                        &mut st,
                        &format!("Saved station \"{name}\""),
                        Some(Duration::from_secs(3)),
                    );
                }
            }
        });
    }
    {
        let weak = window.as_weak();
        let db = Rc::clone(&db);
        let ui_state = Rc::clone(&ui_state);
        window.on_start_saved_station(move |station_name| {
            let Some(win) = weak.upgrade() else { return };
            let mut st = ui_state.borrow_mut();
            let Ok(stations) = StationsFile::load(&st.stations_path) else {
                return;
            };
            let Some(found) = stations
                .saved
                .into_iter()
                .find(|s| s.name.eq_ignore_ascii_case(station_name.as_str()))
            else {
                return;
            };
            start_radio_with_filter(&win, &db.borrow(), &mut st, found.filter);
        });
    }
    {
        let weak = window.as_weak();
        let ui_state = Rc::clone(&ui_state);
        window.on_load_saved_station(move |station_name| {
            let Some(win) = weak.upgrade() else { return };
            let mut st = ui_state.borrow_mut();
            let Ok(stations) = StationsFile::load(&st.stations_path) else {
                return;
            };
            let Some(found) = stations
                .saved
                .into_iter()
                .find(|s| s.name.eq_ignore_ascii_case(station_name.as_str()))
            else {
                return;
            };
            st.radio_builder.load_filter(&found.filter);
            win.set_radio_filter_query(SharedString::new());
            win.set_radio_save_open(false);
            sync_radio_builder_to_ui(&win, &mut st);
        });
    }
    {
        let weak = window.as_weak();
        let ui_state = Rc::clone(&ui_state);
        window.on_delete_saved_station(move |station_name| {
            let Some(win) = weak.upgrade() else { return };
            let mut st = ui_state.borrow_mut();
            if let Ok(mut stations) = StationsFile::load(&st.stations_path) {
                if stations.delete_station(station_name.as_str()) {
                    let _ = stations.save(&st.stations_path);
                    sync_stations_to_ui(&win, &mut st);
                }
            }
        });
    }
    {
        let weak = window.as_weak();
        let db = Rc::clone(&db);
        let ui_state = Rc::clone(&ui_state);
        window.on_start_recent_station(move |idx| {
            let Some(win) = weak.upgrade() else { return };
            let mut st = ui_state.borrow_mut();
            if idx < 0 {
                return;
            }
            let Some(recent) = st.recent_stations_cache.get(idx as usize).cloned() else {
                return;
            };
            start_radio_with_filter(&win, &db.borrow(), &mut st, recent.filter);
        });
    }
    {
        let weak = window.as_weak();
        let ui_state = Rc::clone(&ui_state);
        window.on_load_recent_station(move |idx| {
            let Some(win) = weak.upgrade() else { return };
            let mut st = ui_state.borrow_mut();
            if idx < 0 {
                return;
            }
            let Some(recent) = st.recent_stations_cache.get(idx as usize).cloned() else {
                return;
            };
            st.radio_builder.load_filter(&recent.filter);
            win.set_radio_filter_query(SharedString::new());
            win.set_radio_save_open(false);
            sync_radio_builder_to_ui(&win, &mut st);
        });
    }

    // Hamburger menu items
    {
        let weak = window.as_weak();
        let db = Rc::clone(&db);
        let ui_state = Rc::clone(&ui_state);
        window.on_select_menu_item(move |item| {
            let Some(win) = weak.upgrade() else { return };
            let ensure_expanded = |w: &MainWindow| {
                if !w.get_queue_open() {
                    w.set_queue_open(true);
                    w.window().set_size(LogicalSize::new(EXPANDED_W, WINDOW_H));
                }
            };
            match item.as_str() {
                "queue" => {
                    ensure_expanded(&win);
                    switch_view_mode(&win, &db.borrow(), &mut ui_state.borrow_mut(), 0);
                }
                "albums" => {
                    ensure_expanded(&win);
                    switch_view_mode(&win, &db.borrow(), &mut ui_state.borrow_mut(), 1);
                }
                "all-songs" => {
                    ensure_expanded(&win);
                    switch_view_mode(&win, &db.borrow(), &mut ui_state.borrow_mut(), 2);
                }
                "playlists" => {
                    ensure_expanded(&win);
                    switch_view_mode(&win, &db.borrow(), &mut ui_state.borrow_mut(), 3);
                }
                "favorites" => {
                    ensure_expanded(&win);
                    switch_view_mode(&win, &db.borrow(), &mut ui_state.borrow_mut(), 4);
                }
                "radio" => {
                    ensure_expanded(&win);
                    switch_view_mode(&win, &db.borrow(), &mut ui_state.borrow_mut(), 5);
                }
                "open-folder" => {
                    start_pick_and_scan_folder(&win, &mut ui_state.borrow_mut());
                }
                "about" => {
                    show_about_page(&win, 0);
                }
                _ => {}
            }
        });
    }

    // About dialog & external link callbacks
    window.set_about_version_text(format!("Version {}", env!("CARGO_PKG_VERSION")).into());
    {
        let weak = window.as_weak();
        window.on_open_about(move |page| {
            if let Some(win) = weak.upgrade() {
                show_about_page(&win, page);
            }
        });
    }
    window.on_open_external_url(|url| {
        open_external_url(url.as_str());
    });
    {
        let weak = window.as_weak();
        let settings = Rc::clone(&settings);
        let ui_state = Rc::clone(&ui_state);
        let path = settings_path.clone();
        window.on_select_disc_skin(move |skin_id| {
            let Some(win) = weak.upgrade() else { return };
            let chosen = {
                let t = skin_id.trim();
                if t.is_empty() {
                    None
                } else {
                    Some(t.to_string())
                }
            };
            {
                let mut s = settings.borrow_mut();
                s.disc_skin = chosen.clone();
                s.disc_art_mode = "full".to_string();
                let _ = s.save(&path);
            }
            apply_disc_skin_to_ui(&win, &ui_state.borrow(), chosen.as_deref());
        });
    }
    {
        let weak = window.as_weak();
        let settings = Rc::clone(&settings);
        let ui_state = Rc::clone(&ui_state);
        let dir = data_dir.clone();
        window.on_reload_skins(move || {
            let Some(win) = weak.upgrade() else { return };
            let mut st = ui_state.borrow_mut();
            st.available_skins = discover_skins_from_dirs(&skin_search_dirs(&dir));
            apply_disc_skin_to_ui(&win, &st, settings.borrow().disc_skin.as_deref());
        });
    }
    {
        let ui_state = Rc::clone(&ui_state);
        window.on_open_skins_folder(move || {
            let skins_dir = ui_state.borrow().skins_dir.clone();
            open_folder_in_file_manager(&skins_dir);
        });
    }

    // Settings & library callbacks
    {
        let weak = window.as_weak();
        let ui_state = Rc::clone(&ui_state);
        window.on_add_folder(move || {
            if let Some(win) = weak.upgrade() {
                start_pick_and_scan_folder(&win, &mut ui_state.borrow_mut());
            }
        });
    }
    {
        let weak = window.as_weak();
        let db = Rc::clone(&db);
        let ui_state = Rc::clone(&ui_state);
        window.on_remove_folder(move |folder_id| {
            let Some(win) = weak.upgrade() else { return };
            if db.borrow().remove_folder(folder_id.as_str()).unwrap_or(false) {
                let mut st = ui_state.borrow_mut();
                st.thumb_cache.clear();
                st.thumb_pending.clear();
                refresh_library_cache(&win, &db.borrow(), &mut st);
                refresh_active_view(&win, &mut st);
            }
        });
    }
    {
        let weak = window.as_weak();
        let ui_state = Rc::clone(&ui_state);
        window.on_rescan_library(move || {
            if let Some(win) = weak.upgrade() {
                start_background_rescan(&win, &mut ui_state.borrow_mut(), "Rescanning library…");
            }
        });
    }
    {
        let ui_state = Rc::clone(&ui_state);
        window.on_refresh_output_devices(move || {
            start_output_devices_refresh(&mut ui_state.borrow_mut());
        });
    }
    {
        let weak = window.as_weak();
        let ui_state = Rc::clone(&ui_state);
        let settings = Rc::clone(&settings);
        let path = settings_path.clone();
        window.on_select_output_device(move |idx| {
            let Some(win) = weak.upgrade() else { return };
            let mut st = ui_state.borrow_mut();
            let Some(next_dev) = st.output_devices.get(idx as usize).cloned() else {
                return;
            };
            let _ = st.engine.set_device_name(next_dev.clone());
            st.configured_device = next_dev.clone();
            win.set_output_device_label(SharedString::from(
                next_dev.as_deref().unwrap_or("System default"),
            ));
            settings.borrow_mut().output_device = next_dev;
            let _ = settings.borrow().save(&path);
            sync_output_devices_to_ui(&win, &st);
            sync_playback_to_ui(&win, &mut st);
        });
    }
    {
        let weak = window.as_weak();
        let db = Rc::clone(&db);
        let settings = Rc::clone(&settings);
        let ui_state = Rc::clone(&ui_state);
        let path = settings_path.clone();
        window.on_settings_changed(move || {
            let Some(win) = weak.upgrade() else { return };
            let mut s = settings.borrow_mut();
            s.theme = if win.get_dark_theme() { "dark" } else { "light" }.to_string();
            s.disc_art_mode = "full".to_string();
            s.spin_enabled = win.get_spin_enabled();
            if !s.spin_enabled {
                win.set_disc_angle(0.0);
            }
            s.spin_speed_rpm =
                f64::from(win.get_spin_speed_rpm()).clamp(MIN_SPIN_SPEED_RPM, MAX_SPIN_SPEED_RPM);
            s.exclusive_mode = win.get_exclusive_mode();
            s.normalization = if win.get_volume_levelling() { "auto" } else { "off" }.to_string();
            s.volume_in_decibels = win.get_volume_in_db();
            s.watch_library = win.get_watch_library();
            s.tray_icon = win.get_tray_icon_enabled();
            s.equalizer_enabled = win.get_eq_enabled();
            s.check_updates_at_startup = win.get_check_updates_at_startup();
            let norm = NormalizationSettings::from_app_settings(&s);
            let _ = s.save(&path);

            let mut st = ui_state.borrow_mut();
            if let Some(t) = &st.tray {
                if s.tray_icon {
                    let _ = t.show();
                } else {
                    let _ = t.hide();
                }
            }
            if st.volume_in_db != s.volume_in_decibels {
                st.volume_in_db = s.volume_in_decibels;
                st.volume_pct = round_for_unit(st.volume_pct, st.volume_in_db);
                apply_volume_to_ui(&win, &st);
            }
            if st.eq_settings.enabled != s.equalizer_enabled {
                st.eq_settings.enabled = s.equalizer_enabled;
                let eq = st.eq_settings.clone();
                st.engine.set_equalizer(eq.clone());
                sync_eq_to_ui(&win, &eq, &s);
            }
            st.engine.set_normalization(norm);
            if !s.normalization.eq_ignore_ascii_case("off") {
                spawn_background_loudness_pass(&mut st);
            }
            if st.watch_enabled != s.watch_library {
                st.watch_enabled = s.watch_library;
                sync_watcher_folders(&db.borrow(), &mut st);
            }
            st.spin_speed_rpm = s.effective_spin_speed_rpm();
            update_disc_blur_cache(&win, &mut st);
            let _ = st.engine.set_exclusive(s.exclusive_mode);
            let palette = st.current_accent;
            apply_accent_to_ui(&win, palette);
            sync_playback_to_ui(&win, &mut st);
        });
    }
    {
        let weak = window.as_weak();
        let settings = Rc::clone(&settings);
        let ui_state = Rc::clone(&ui_state);
        let path = settings_path.clone();
        window.on_select_eq_preset(move |preset_id| {
            let Some(win) = weak.upgrade() else { return };
            let found = find_any_preset(&settings.borrow(), preset_id.as_str());
            let Some((id, gains)) = found else {
                return;
            };
            let mut st = ui_state.borrow_mut();
            st.eq_settings.enabled = true;
            st.eq_settings.gains = gains;
            st.eq_settings.preset = Some(id);
            win.set_eq_enabled(true);
            apply_eq_and_save(&win, &mut st, &mut settings.borrow_mut(), &path);
        });
    }
    {
        let weak = window.as_weak();
        let settings = Rc::clone(&settings);
        let ui_state = Rc::clone(&ui_state);
        let path = settings_path.clone();
        window.on_save_eq_preset(move |preset_name| {
            let Some(win) = weak.upgrade() else { return };
            let mut st = ui_state.borrow_mut();
            let mut s = settings.borrow_mut();
            match save_user_preset(&mut s, preset_name.as_str(), &st.eq_settings.gains) {
                Ok(saved_key) => {
                    let label = format_preset_label(&saved_key);
                    st.eq_settings.preset = Some(saved_key);
                    win.set_eq_save_name(SharedString::new());
                    win.set_eq_save_open(false);
                    apply_eq_and_save(&win, &mut st, &mut s, &path);
                    set_status_notice(
                        &win,
                        &mut st,
                        &format!("Saved EQ preset \"{label}\""),
                        Some(Duration::from_secs(3)),
                    );
                }
                Err(musicspin_core::Error::InvalidArgument(msg)) => {
                    set_status_notice(&win, &mut st, &msg, Some(Duration::from_secs(4)));
                }
                Err(err) => {
                    set_status_notice(
                        &win,
                        &mut st,
                        &err.to_string(),
                        Some(Duration::from_secs(4)),
                    );
                }
            }
        });
    }
    {
        let weak = window.as_weak();
        let settings = Rc::clone(&settings);
        let ui_state = Rc::clone(&ui_state);
        let path = settings_path.clone();
        window.on_delete_eq_preset(move |preset_id| {
            let Some(win) = weak.upgrade() else { return };
            let mut st = ui_state.borrow_mut();
            let mut s = settings.borrow_mut();
            match delete_user_preset(&mut s, preset_id.as_str()) {
                Ok(true) => {
                    let label = format_preset_label(preset_id.as_str());
                    if st
                        .eq_settings
                        .preset
                        .as_deref()
                        .is_some_and(|p| p.eq_ignore_ascii_case(preset_id.as_str()))
                    {
                        st.eq_settings.preset = matching_any_preset(&s, &st.eq_settings.gains);
                    }
                    apply_eq_and_save(&win, &mut st, &mut s, &path);
                    set_status_notice(
                        &win,
                        &mut st,
                        &format!("Deleted EQ preset \"{label}\""),
                        Some(Duration::from_secs(3)),
                    );
                }
                Ok(false) => {}
                Err(musicspin_core::Error::InvalidArgument(msg)) => {
                    set_status_notice(&win, &mut st, &msg, Some(Duration::from_secs(4)));
                }
                Err(err) => {
                    set_status_notice(
                        &win,
                        &mut st,
                        &err.to_string(),
                        Some(Duration::from_secs(4)),
                    );
                }
            }
        });
    }
    {
        let weak = window.as_weak();
        let settings = Rc::clone(&settings);
        let ui_state = Rc::clone(&ui_state);
        let path = settings_path.clone();
        window.on_set_eq_band(move |band_idx, gain_db| {
            let Some(win) = weak.upgrade() else { return };
            let idx = band_idx as usize;
            if idx >= BAND_COUNT {
                return;
            }
            let mut st = ui_state.borrow_mut();
            let mut s = settings.borrow_mut();
            st.eq_settings.enabled = true;
            st.eq_settings.gains[idx] = f64::from(gain_db).clamp(-12.0, 12.0);
            st.eq_settings.preset = matching_any_preset(&s, &st.eq_settings.gains);
            win.set_eq_enabled(true);
            apply_eq_and_save(&win, &mut st, &mut s, &path);
        });
    }
    {
        let weak = window.as_weak();
        let settings = Rc::clone(&settings);
        let ui_state = Rc::clone(&ui_state);
        let path = settings_path.clone();
        window.on_reset_eq(move || {
            let Some(win) = weak.upgrade() else { return };
            let mut st = ui_state.borrow_mut();
            st.eq_settings.gains = [0.0; BAND_COUNT];
            st.eq_settings.preamp_db = 0.0;
            st.eq_settings.preset = Some("flat".to_string());
            apply_eq_and_save(&win, &mut st, &mut settings.borrow_mut(), &path);
        });
    }
    {
        let weak = window.as_weak();
        let ui_state = Rc::clone(ui_state);
        window.on_check_for_updates(move || {
            let Some(win) = weak.upgrade() else { return };
            ui_state.borrow_mut().updater.start_check(&win, true);
        });
    }
    {
        let weak = window.as_weak();
        let ui_state = Rc::clone(ui_state);
        window.on_open_update_action(move || {
            let Some(win) = weak.upgrade() else { return };
            ui_state
                .borrow_mut()
                .updater
                .open_action_from_settings(&win);
        });
    }
    {
        let weak = window.as_weak();
        let ui_state = Rc::clone(ui_state);
        window.on_dismiss_update_dialog(move || {
            let Some(win) = weak.upgrade() else { return };
            ui_state.borrow_mut().updater.dismiss_dialog(&win);
        });
    }
    {
        let weak = window.as_weak();
        let ui_state = Rc::clone(ui_state);
        window.on_confirm_update(move || {
            let Some(win) = weak.upgrade() else { return };
            ui_state
                .borrow_mut()
                .updater
                .start_download_and_install(&win);
        });
    }
    {
        let weak = window.as_weak();
        let ui_state = Rc::clone(ui_state);
        window.on_cancel_update(move || {
            let Some(win) = weak.upgrade() else { return };
            ui_state.borrow_mut().updater.cancel_download(&win);
        });
    }
    {
        let weak = window.as_weak();
        let ui_state = Rc::clone(ui_state);
        window.on_retry_update(move || {
            let Some(win) = weak.upgrade() else { return };
            ui_state.borrow_mut().updater.retry(&win);
        });
    }
    {
        let weak = window.as_weak();
        let ui_state = Rc::clone(ui_state);
        window.on_restart_for_update(move || {
            let Some(win) = weak.upgrade() else { return };
            let mut st = ui_state.borrow_mut();
            let Some(exe_path) = st.updater.installed_binary_for_restart() else {
                return;
            };
            st.restart_exe_on_exit = Some(exe_path);
            save_persisted_queue(&mut st);
            st.engine.stop();
            if let Some(t) = &st.tray {
                let _ = t.hide();
            }
            let _ = win.hide();
            let _ = slint::quit_event_loop();
        });
    }
}

fn save_persisted_queue(state: &mut UiState) {
    let path = state.queue_path.clone();
    let _ = PersistedQueue::from_engine(&mut state.engine).save(&path);
}

fn spawn_background_loudness_pass(state: &mut UiState) {
    if state.bg_loudness_running {
        return;
    }
    state.bg_loudness_running = true;
    let db_path = state.library_db_path.clone();
    let _ = thread::Builder::new()
        .name("musicspin-r128".into())
        .spawn(move || {
            if let Ok(bg_db) = LibraryDb::open(&db_path) {
                if let Ok(tracks) = bg_db.list_unmeasured_tracks(250) {
                    for t in tracks {
                        if let Ok(res) = measure_file_loudness(Path::new(&t.path)) {
                            let _ = bg_db.update_track_replaygain(
                                &t.id,
                                res.track_gain_db,
                                res.track_peak,
                            );
                        }
                    }
                }
            }
        });
}

fn extract_window_hwnd(win: &MainWindow) -> Option<isize> {
    #[cfg(windows)]
    {
        use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
        win.window()
            .with_winit_window(|w| {
                let handle = w.window_handle().ok()?;
                match handle.as_raw() {
                    RawWindowHandle::Win32(h) => Some(h.hwnd.get()),
                    _ => None,
                }
            })
            .flatten()
    }
    #[cfg(not(windows))]
    {
        let _ = win;
        None
    }
}

fn ensure_taskbar_toolbar(win: &MainWindow, state: &mut UiState) {
    if state.taskbar_toolbar.is_some() || state.taskbar_attach_attempted {
        return;
    }
    let Some(hwnd) = extract_window_hwnd(win) else {
        return;
    };
    state.taskbar_attach_attempted = true;
    let status = state.engine.status();
    let initial = TaskbarMediaState {
        playing: status.state == PlaybackState::Playing,
        has_track: status.current_track.is_some(),
    };
    state.taskbar_toolbar = TaskbarToolbar::attach(hwnd, initial);
}

fn drain_taskbar_commands(win: &MainWindow, state: &mut UiState) {
    let cmds = match &mut state.taskbar_toolbar {
        Some(tb) => tb.poll_commands(),
        None => return,
    };
    let mut changed = false;
    for cmd in cmds {
        let res = match cmd {
            TaskbarCommand::Previous => state.engine.prev(),
            TaskbarCommand::TogglePlay => state.engine.toggle_play(),
            TaskbarCommand::Next => state.engine.next(),
        };
        if res.is_ok() {
            changed = true;
        }
    }
    if changed {
        save_persisted_queue(state);
        sync_playback_to_ui(win, state);
    }
}

fn drain_media_commands(
    win: &MainWindow,
    settings: &mut AppSettings,
    settings_path: &Path,
    state: &mut UiState,
) {
    let mut cmds = Vec::new();
    if let Some(rx) = &state.media_rx {
        while let Ok(cmd) = rx.try_recv() {
            cmds.push(cmd);
        }
    }
    for cmd in cmds {
        let outcome = apply_media_command(
            cmd,
            &mut state.engine,
            &mut state.volume_pct,
            &mut state.muted,
        );
        if outcome.volume_changed {
            apply_volume_and_save(win, state, settings, settings_path);
        }
        if outcome.playback_changed {
            save_persisted_queue(state);
            sync_playback_to_ui(win, state);
        }
        if outcome.raise_window {
            win.window().set_minimized(false);
            let _ = win.show();
            win.window().with_winit_window(|w| {
                w.focus_window();
            });
        }
        if outcome.quit {
            save_persisted_queue(state);
            if let Some(t) = &state.tray {
                let _ = t.hide();
            }
            let _ = win.hide();
            let _ = slint::quit_event_loop();
            break;
        }
    }
}

fn drain_ipc_requests(
    win: &MainWindow,
    db: &LibraryDb,
    settings: &mut AppSettings,
    settings_path: &Path,
    state: &mut UiState,
) {
    let mut pending = Vec::new();
    if let Some(rx) = &state.ipc_rx {
        while let Ok(call) = rx.try_recv() {
            pending.push(call);
        }
    }
    for call in pending {
        let (command, responder) = call.into_parts();
        let (resp, mutation) = {
            let mut ctx = LiveControlContext {
                engine: &mut state.engine,
                db,
                settings,
                settings_path,
                volume_pct: &mut state.volume_pct,
                muted: &mut state.muted,
            };
            dispatch_ipc_command(command, &mut ctx)
        };
        if mutation.settings {
            state.repeat_mode = RepeatMode::parse(&settings.repeat);
            state.volume_in_db = settings.volume_in_decibels;
            apply_settings_to_ui(win, settings);
        }
        if mutation.volume {
            apply_volume_to_ui(win, state);
        }
        if mutation.equalizer {
            state.eq_settings = state.engine.equalizer();
            sync_eq_to_ui(win, &state.eq_settings, settings);
        }
        if mutation.library {
            state.thumb_cache.clear();
            state.thumb_pending.clear();
            refresh_library_cache(win, db, state);
            refresh_active_view(win, state);
        }
        if mutation.playback {
            sync_playback_to_ui(win, state);
        }
        responder.respond(resp);
        if mutation.quit {
            if let Some(t) = &state.tray {
                let _ = t.hide();
            }
            let _ = win.hide();
            let _ = slint::quit_event_loop();
            break;
        }
    }
}

fn switch_view_mode(win: &MainWindow, _db: &LibraryDb, state: &mut UiState, mode: i32) {
    state.view_mode = mode;
    win.set_view_mode(mode);
    if mode != 1 {
        win.set_selected_album_id(SharedString::new());
    }
    if mode != 3 {
        win.set_selected_playlist_id(SharedString::new());
    }
    if mode == 5 {
        sync_stations_to_ui(win, state);
        sync_radio_builder_to_ui(win, state);
    } else {
        state.radio_builder.dismiss_suggestions();
        win.set_radio_save_open(false);
    }
    refresh_active_view(win, state);
}

fn move_playlist_track_by_visual_index(
    db: &LibraryDb,
    playlist_id: &str,
    from_visual: usize,
    to_visual: usize,
) -> bool {
    let Ok(entries) = db.list_playlist_track_entries(playlist_id) else {
        return false;
    };
    let (Some((from_pos, _)), Some((to_pos, _))) =
        (entries.get(from_visual), entries.get(to_visual))
    else {
        return false;
    };
    db.move_playlist_entry(playlist_id, *from_pos, *to_pos).is_ok()
}

fn refresh_album_detail_ui(
    win: &MainWindow,
    db: &LibraryDb,
    state: &UiState,
    album_id: &str,
) {
    let Some(album) = state.all_albums.iter().find(|a| a.album_id == album_id) else {
        win.set_selected_album_id(SharedString::new());
        win.set_album_detail_tracks(ModelRc::new(VecModel::from(Vec::<SongListItem>::new())));
        return;
    };
    let tracks = db.list_album_tracks(&album.album_id).unwrap_or_default();
    let active_id = state.last_track_id.as_deref();
    let items: Vec<SongListItem> = tracks
        .iter()
        .enumerate()
        .map(|(i, t)| SongListItem {
            row_index: i as i32,
            track_id: SharedString::from(t.id.as_str()),
            title: SharedString::from(t.title.as_str()),
            subtitle: SharedString::from(t.artist.as_str()),
            duration: SharedString::from(format_duration(t.duration_seconds)),
            active: active_id == Some(t.id.as_str()),
            favorite: state.favorite_ids.contains(&t.id),
            is_header: false,
        })
        .collect();
    win.set_selected_album_id(SharedString::from(album.album_id.as_str()));
    win.set_selected_album_title(SharedString::from(album.title.as_str()));
    win.set_selected_album_artist(SharedString::from(album.album_artist.as_str()));
    win.set_album_detail_tracks(ModelRc::new(VecModel::from(items)));
}

fn refresh_playlist_detail_ui(
    win: &MainWindow,
    db: &LibraryDb,
    state: &UiState,
    playlist_id: &str,
) {
    let Ok(Some(pl)) = db.find_playlist(playlist_id) else {
        win.set_selected_playlist_id(SharedString::new());
        win.set_playlist_detail_tracks(ModelRc::new(VecModel::from(Vec::<SongListItem>::new())));
        return;
    };
    let entries = db.list_playlist_track_entries(&pl.id).unwrap_or_default();
    let total_duration: f64 = entries.iter().map(|(_, t)| t.duration_seconds).sum();
    let active_id = state.last_track_id.as_deref();
    let items: Vec<SongListItem> = entries
        .iter()
        .map(|(entry_pos, t)| SongListItem {
            row_index: *entry_pos as i32,
            track_id: SharedString::from(t.id.as_str()),
            title: SharedString::from(t.title.as_str()),
            subtitle: SharedString::from(t.artist.as_str()),
            duration: SharedString::from(format_duration(t.duration_seconds)),
            active: active_id == Some(t.id.as_str()),
            favorite: state.favorite_ids.contains(&t.id),
            is_header: false,
        })
        .collect();
    let subtitle = format!(
        "{} {} · {}",
        items.len(),
        if items.len() == 1 { "track" } else { "tracks" },
        format_duration_long(total_duration)
    );
    win.set_selected_playlist_id(SharedString::from(pl.id.as_str()));
    win.set_selected_playlist_title(SharedString::from(pl.name.as_str()));
    win.set_selected_playlist_subtitle(SharedString::from(subtitle));
    win.set_playlist_detail_tracks(ModelRc::new(VecModel::from(items)));
}

fn start_radio_with_filter(
    win: &MainWindow,
    db: &LibraryDb,
    state: &mut UiState,
    filter: RadioFilter,
) {
    let pool = db.radio_pool(&filter).unwrap_or_default();
    if pool.is_empty() {
        set_status_notice(
            win,
            state,
            "No tracks match this radio station",
            Some(Duration::from_secs(3)),
        );
        return;
    }
    let favs = db.list_favorite_ids().unwrap_or_default();
    if state.engine.start_radio(pool, filter.clone(), favs, true).is_ok() {
        if let Ok(mut stations) = StationsFile::load(&state.stations_path) {
            stations.record_recent(filter);
            let _ = stations.save(&state.stations_path);
        }
        sync_stations_to_ui(win, state);
        state.last_track_id = None;
        sync_playback_to_ui(win, state);
        refresh_active_view(win, state);
    }
}

fn sync_radio_builder_to_ui(win: &MainWindow, state: &mut UiState) {
    state.radio_builder.recompute_suggestions(&state.all_tracks);
    let preview = state.radio_builder.preview();
    let match_count = count_radio_matches(&state.all_tracks, &preview.filter, &state.favorite_ids);

    let chips: Vec<RadioChipItem> = state
        .radio_builder
        .tokens
        .iter()
        .map(|tok| RadioChipItem {
            kind_label: SharedString::from(tok.kind.short_label()),
            label: SharedString::from(tok.display_label()),
            excluded: tok.excluded,
        })
        .collect();
    win.set_radio_chips(ModelRc::new(VecModel::from(chips)));

    let suggestions: Vec<RadioSuggestionItem> = state
        .radio_builder
        .suggestions
        .iter()
        .map(|sug| RadioSuggestionItem {
            kind_label: SharedString::from(sug.kind.short_label()),
            value: SharedString::from(sug.value.as_str()),
            count: sug.track_count as i32,
            excluded: sug.excluded,
        })
        .collect();
    win.set_radio_suggestions(ModelRc::new(VecModel::from(suggestions)));
    win.set_radio_suggestion_index(
        state
            .radio_builder
            .selected_suggestion
            .map(|i| i as i32)
            .unwrap_or(-1),
    );

    win.set_radio_active_facet(RadioBuilderState::facet_to_id(
        state.radio_builder.active_facet,
    ));
    win.set_radio_hires_only(state.radio_builder.hi_res);
    win.set_radio_favorites_only(state.radio_builder.favorites);
    win.set_radio_prefer_favorites(state.radio_builder.prefer_favorites);
    win.set_radio_has_filters(state.radio_builder.has_filters());
    win.set_radio_match_count(match_count as i32);
    win.set_radio_draft_error(SharedString::from(
        preview.draft_error.as_deref().unwrap_or(""),
    ));
}

fn sync_stations_to_ui(win: &MainWindow, state: &mut UiState) {
    let stations = StationsFile::load(&state.stations_path).unwrap_or_default();
    let saved_items: Vec<SavedStationItem> = stations
        .saved
        .into_iter()
        .map(|s| SavedStationItem {
            name: SharedString::from(s.name),
            description: SharedString::from(s.filter.describe()),
        })
        .collect();
    win.set_saved_stations(ModelRc::new(VecModel::from(saved_items)));

    let recent_items: Vec<RecentStationItem> = stations
        .recent
        .iter()
        .enumerate()
        .map(|(idx, r)| RecentStationItem {
            index: idx as i32,
            description: SharedString::from(r.filter.describe()),
        })
        .collect();
    state.recent_stations_cache = stations.recent;
    win.set_recent_stations(ModelRc::new(VecModel::from(recent_items)));
}

fn set_status_notice(win: &MainWindow, state: &mut UiState, text: &str, ttl: Option<Duration>) {
    win.set_status_notice_text(SharedString::from(text));
    state.status_notice_until = ttl.map(|d| Instant::now() + d);
}

fn format_scan_summary(report: &ScanReport) -> String {
    let mut parts = Vec::new();
    if report.tracks_added > 0 {
        parts.push(format!("+{} added", report.tracks_added));
    }
    if report.tracks_updated > 0 {
        parts.push(format!("~{} updated", report.tracks_updated));
    }
    if report.tracks_removed > 0 {
        parts.push(format!("-{} removed", report.tracks_removed));
    }
    if report.issues_recorded > 0 {
        parts.push(format!("{} skipped", report.issues_recorded));
    }
    if parts.is_empty() {
        format!(
            "Library up to date ({} folder{})",
            report.folders_scanned,
            if report.folders_scanned == 1 { "" } else { "s" }
        )
    } else {
        format!("Library scan complete: {}", parts.join(", "))
    }
}

fn spawn_scan_worker(
    db_path: PathBuf,
    pick_new_folder: bool,
    initial_label: String,
    tx: mpsc::Sender<LibraryScanEvent>,
) {
    let _ = thread::Builder::new()
        .name("musicspin-library-scan".into())
        .spawn(move || {
            let folder_to_add = if pick_new_folder {
                let _ = tx.send(LibraryScanEvent::Status("Choose a music folder…".into()));
                match rfd::FileDialog::new().pick_folder() {
                    Some(f) => Some(f),
                    None => {
                        let _ = tx.send(LibraryScanEvent::Cancelled);
                        return;
                    }
                }
            } else {
                None
            };

            let bg_db = match LibraryDb::open(&db_path) {
                Ok(db) => db,
                Err(e) => {
                    let _ = tx.send(LibraryScanEvent::Finished(Err(format!(
                        "Failed to open library database: {e}"
                    ))));
                    return;
                }
            };

            if let Some(folder) = folder_to_add {
                let folder_name = folder
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("music folder");
                let _ = tx.send(LibraryScanEvent::Status(format!(
                    "Adding {folder_name}…"
                )));
                if let Err(e) = bg_db.add_folder(&folder) {
                    let _ = tx.send(LibraryScanEvent::Finished(Err(format!(
                        "Could not add folder: {e}"
                    ))));
                    return;
                }
            } else {
                let _ = tx.send(LibraryScanEvent::Status(initial_label));
            }

            let mut last_emit = Instant::now() - Duration::from_secs(1);
            let result = bg_db.scan_all_folders_with_progress(|prog| {
                let now = Instant::now();
                if now.duration_since(last_emit) >= Duration::from_millis(65)
                    || prog.files_scanned == 1
                {
                    last_emit = now;
                    let msg = if prog.current_file.is_empty() {
                        format!(
                            "Scanning library ({}/{}) · {} files (+{})",
                            prog.folder_index,
                            prog.folder_count,
                            prog.files_scanned,
                            prog.tracks_added
                        )
                    } else {
                        format!(
                            "Scanning library · {} files (+{}) · {}",
                            prog.files_scanned, prog.tracks_added, prog.current_file
                        )
                    };
                    let _ = tx.send(LibraryScanEvent::Status(msg));
                }
            });

            match result {
                Ok(report) => {
                    let _ = tx.send(LibraryScanEvent::Finished(Ok(report)));
                }
                Err(e) => {
                    let _ = tx.send(LibraryScanEvent::Finished(Err(format!(
                        "Library scan failed: {e}"
                    ))));
                }
            }
        });
}

fn start_pick_and_scan_folder(win: &MainWindow, state: &mut UiState) {
    if state.bg_scan_rx.is_some() {
        set_status_notice(
            win,
            state,
            "Library scan already in progress…",
            Some(Duration::from_secs(3)),
        );
        return;
    }
    let (tx, rx) = mpsc::channel();
    state.bg_scan_rx = Some(rx);
    set_status_notice(win, state, "Choose a music folder…", None);
    spawn_scan_worker(
        state.library_db_path.clone(),
        true,
        "Scanning folder…".to_string(),
        tx,
    );
}

fn start_background_rescan(win: &MainWindow, state: &mut UiState, label: &str) {
    if state.bg_scan_rx.is_some() {
        state.bg_scan_queued = true;
        return;
    }
    let (tx, rx) = mpsc::channel();
    state.bg_scan_rx = Some(rx);
    set_status_notice(win, state, label, None);
    spawn_scan_worker(state.library_db_path.clone(), false, label.to_string(), tx);
}

fn apply_settings_to_ui(win: &MainWindow, s: &AppSettings) {
    win.set_dark_theme(s.is_dark());
    win.set_full_disc_art(true);
    win.set_spin_enabled(s.spin_enabled);
    if !s.spin_enabled {
        win.set_disc_angle(0.0);
    }
    win.set_exclusive_mode(s.exclusive_mode);
    win.set_shuffle(s.shuffle);
    win.set_repeat_mode(repeat_mode_to_int(RepeatMode::parse(&s.repeat)));
    win.set_volume_levelling(!s.normalization.eq_ignore_ascii_case("off"));
    win.set_volume_in_db(s.volume_in_decibels);
    win.set_watch_library(s.watch_library);
    win.set_tray_icon_enabled(s.tray_icon);
    win.set_eq_enabled(s.equalizer_enabled);
    win.set_check_updates_at_startup(s.check_updates_at_startup);
    win.set_spin_speed_rpm(
        (s.effective_spin_speed_rpm().round() as i32)
            .clamp(MIN_SPIN_SPEED_RPM as i32, MAX_SPIN_SPEED_RPM as i32),
    );
    win.set_output_device_label(SharedString::from(
        s.output_device.as_deref().unwrap_or("System default"),
    ));
}

fn apply_volume_to_ui(win: &MainWindow, state: &UiState) {
    win.set_muted(state.muted);
    win.set_volume_bar_fraction(volume_to_bar_fraction(state.volume_pct, state.volume_in_db));
    win.set_volume_icon_state(volume_icon_state(state.volume_pct, state.muted, state.volume_in_db));
    win.set_volume_text(SharedString::from(format_volume(
        state.volume_pct,
        state.volume_in_db,
    )));
    win.set_volume_is_bit_perfect((state.volume_pct - 100.0).abs() < 1e-6);
}

fn apply_volume_and_save(
    win: &MainWindow,
    state: &mut UiState,
    settings: &mut AppSettings,
    path: &Path,
) {
    let linear = if state.muted {
        0.0
    } else {
        (state.volume_pct / 100.0).clamp(0.0, 1.0) as f32
    };
    state.engine.set_volume(linear);
    apply_volume_to_ui(win, state);
    settings.volume = (state.volume_pct / 100.0).clamp(0.0, 1.0);
    settings.muted = state.muted;
    let _ = settings.save(path);
}

fn start_output_devices_refresh(state: &mut UiState) {
    if state.device_refresh_rx.is_some() {
        return;
    }
    let (tx, rx) = mpsc::sync_channel::<(Vec<Option<String>>, String)>(1);
    let provider = Arc::clone(&state.audio_provider);
    if thread::Builder::new()
        .name("musicspin-audio-devs".into())
        .spawn(move || {
            let mut devices: Vec<Option<String>> = vec![None];
            let mut default_name = "System default".to_string();
            if let Ok(devs) = provider.list_devices() {
                for d in devs {
                    if d.is_default {
                        default_name = d.name.clone();
                    }
                    devices.push(Some(d.name));
                }
            }
            let _ = tx.send((devices, default_name));
        })
        .is_ok()
    {
        state.device_refresh_rx = Some(rx);
    }
}

fn drain_ready_output_devices(win: &MainWindow, state: &mut UiState) {
    let result = match state.device_refresh_rx.as_ref() {
        Some(rx) => match rx.try_recv() {
            Ok(data) => Some(Ok(data)),
            Err(mpsc::TryRecvError::Disconnected) => Some(Err(())),
            Err(mpsc::TryRecvError::Empty) => None,
        },
        None => None,
    };
    if let Some(res) = result {
        state.device_refresh_rx = None;
        if let Ok((devices, default_name)) = res {
            let changed = state.output_devices != devices || state.default_device_name != default_name;
            state.output_devices = devices;
            state.default_device_name = default_name;
            if changed {
                sync_output_devices_to_ui(win, state);
            }
        }
    }
}

fn sync_output_devices_to_ui(win: &MainWindow, state: &UiState) {
    let items: Vec<OutputDeviceItem> = state
        .output_devices
        .iter()
        .map(|dev| OutputDeviceItem {
            label: SharedString::from(dev.as_deref().unwrap_or("System default")),
            selected: *dev == state.configured_device,
        })
        .collect();
    win.set_output_devices(ModelRc::new(VecModel::from(items)));
}

fn sync_eq_to_ui(win: &MainWindow, eq: &EqualizerSettings, settings: &AppSettings) {
    let label = eq.display_preset_label_with_settings(settings);
    win.set_eq_preset_label(SharedString::from(label.as_str()));

    let headroom = eq.headroom_db(48_000);
    let headroom_text = if eq.is_active() && headroom >= 0.05 {
        format!("−{headroom:.1} dB headroom")
    } else {
        String::new()
    };
    win.set_eq_headroom_text(SharedString::from(headroom_text));

    let mut presets: Vec<EqPresetItem> = BUILTIN_PRESETS
        .iter()
        .map(|p| EqPresetItem {
            id: SharedString::from(p.id),
            label: SharedString::from(p.label),
            selected: eq.preset.as_deref() == Some(p.id),
            is_user: false,
        })
        .collect();
    for (id, _) in list_user_presets(settings) {
        let selected = eq
            .preset
            .as_deref()
            .is_some_and(|p| p.eq_ignore_ascii_case(&id));
        presets.push(EqPresetItem {
            label: SharedString::from(format_preset_label(&id)),
            id: SharedString::from(id),
            selected,
            is_user: true,
        });
    }
    win.set_eq_presets(ModelRc::new(VecModel::from(presets)));

    let bands: Vec<EqBandItem> = BAND_LABELS
        .iter()
        .enumerate()
        .map(|(i, &lbl)| EqBandItem {
            label: SharedString::from(lbl),
            gain_db: eq.gains[i] as f32,
        })
        .collect();
    win.set_eq_bands(ModelRc::new(VecModel::from(bands)));
}

fn apply_eq_and_save(
    win: &MainWindow,
    state: &mut UiState,
    settings: &mut AppSettings,
    path: &Path,
) {
    let eq = state.eq_settings.clamped();
    state.eq_settings = eq.clone();
    state.engine.set_equalizer(eq.clone());
    eq.apply_to_app_settings(settings);
    sync_eq_to_ui(win, &eq, settings);
    let _ = settings.save(path);
}

fn sync_watcher_folders(db: &LibraryDb, state: &mut UiState) {
    let folders: Vec<PathBuf> = db
        .list_folders()
        .unwrap_or_default()
        .into_iter()
        .map(|f| PathBuf::from(f.path))
        .collect();
    state.watcher.sync_folders(state.watch_enabled, &folders);
}

fn poll_library_watcher(win: &MainWindow, db: &LibraryDb, state: &mut UiState) {
    // 1. Auto-clear timed completion notices once expired (when no scan is active)
    if state.bg_scan_rx.is_none() {
        if let Some(until) = state.status_notice_until {
            if Instant::now() >= until {
                state.status_notice_until = None;
                win.set_status_notice_text(SharedString::new());
            }
        }
    }

    // 2. Drain non-blocking background scan progress & completion events
    let mut scan_done: Option<Option<Result<ScanReport, String>>> = None;
    let mut latest_status: Option<String> = None;
    if let Some(rx) = state.bg_scan_rx.as_ref() {
        loop {
            match rx.try_recv() {
                Ok(LibraryScanEvent::Status(msg)) => latest_status = Some(msg),
                Ok(LibraryScanEvent::Finished(res)) => {
                    scan_done = Some(Some(res));
                    break;
                }
                Ok(LibraryScanEvent::Cancelled) | Err(mpsc::TryRecvError::Disconnected) => {
                    scan_done = Some(None);
                    break;
                }
                Err(mpsc::TryRecvError::Empty) => break,
            }
        }
    }
    if let Some(msg) = latest_status {
        set_status_notice(win, state, &msg, None);
    }
    if let Some(outcome) = scan_done {
        state.bg_scan_rx = None;
        match outcome {
            Some(Ok(report)) => {
                state.thumb_cache.clear();
                state.thumb_pending.clear();
                refresh_library_cache(win, db, state);
                if state.engine.status().current_track.is_none() && !state.all_tracks.is_empty() {
                    let initial = state.all_tracks.clone();
                    let _ = state.engine.load_queue(initial, 0, false);
                    sync_playback_to_ui(win, state);
                }
                refresh_active_view(win, state);
                let summary = format_scan_summary(&report);
                set_status_notice(win, state, &summary, Some(Duration::from_secs(5)));
            }
            Some(Err(err)) => {
                set_status_notice(win, state, &err, Some(Duration::from_secs(5)));
            }
            None => {
                state.status_notice_until = None;
                win.set_status_notice_text(SharedString::new());
            }
        }
    }

    // 3. Launch queued or watcher-triggered background rescan
    if state.watcher.take_ready_rescan() {
        state.bg_scan_queued = true;
    }
    if state.bg_scan_rx.is_none() && state.bg_scan_queued {
        state.bg_scan_queued = false;
        start_background_rescan(win, state, "Updating library…");
    }
}

fn refresh_library_cache(win: &MainWindow, db: &LibraryDb, state: &mut UiState) {
    let folders = db.list_folders().unwrap_or_default();
    let stats = db.stats().ok();
    let summary = if folders.is_empty() {
        "No folders added".to_string()
    } else if let Some(st) = stats {
        format!(
            "{} folder{} · {} tracks",
            folders.len(),
            if folders.len() == 1 { "" } else { "s" },
            st.tracks
        )
    } else {
        format!("{} folders", folders.len())
    };
    win.set_folders_summary(SharedString::from(summary));
    let folder_items: Vec<FolderListItem> = folders
        .iter()
        .map(|f| FolderListItem {
            folder_id: SharedString::from(f.id.as_str()),
            path: SharedString::from(f.path.as_str()),
            track_count: f.track_count as i32,
        })
        .collect();
    win.set_library_folders(ModelRc::new(VecModel::from(folder_items)));
    sync_stations_to_ui(win, state);

    state.all_tracks = db.list_tracks(50_000).unwrap_or_default();
    state.all_albums = db.list_albums().unwrap_or_default();
    state.all_playlists = db.list_playlists().unwrap_or_default();
    state.lossless_albums = state
        .all_tracks
        .iter()
        .filter(|t| t.is_lossless)
        .map(|t| t.album_id.clone())
        .collect();
    sync_watcher_folders(db, state);
    refresh_favorites_cache(win, db, state);
}

fn refresh_favorites_cache(win: &MainWindow, db: &LibraryDb, state: &mut UiState) {
    state.favorite_ids = db.list_favorite_ids().unwrap_or_default();
    state.favorite_tracks = db.list_favorite_tracks().unwrap_or_default();
    state.favorite_albums = state
        .favorite_tracks
        .iter()
        .map(|t| t.album_id.clone())
        .collect();
    win.set_favorites_count_text(SharedString::from(state.favorite_tracks.len().to_string()));
    sync_radio_builder_to_ui(win, state);
}

fn apply_handover_to_ui(
    win: &MainWindow,
    db: &LibraryDb,
    state: &mut UiState,
    snap: LiveHandoverSnapshot,
) {
    state.volume_pct = snap.status.volume_pct.clamp(0.0, 100.0);
    state.muted = snap.status.muted;
    state.repeat_mode = snap.status.playback.repeat;
    state.engine.set_repeat(snap.status.playback.repeat);
    state.engine.set_shuffle(snap.status.playback.shuffle);
    state.engine.set_volume(if state.muted {
        0.0
    } else {
        (state.volume_pct / 100.0) as f32
    });
    state.engine.set_normalization(snap.status.normalization);
    apply_volume_to_ui(win, state);
    win.set_shuffle(snap.status.playback.shuffle);
    win.set_repeat_mode(repeat_mode_to_int(state.repeat_mode));

    let targets: Vec<String> = snap
        .queue
        .items
        .iter()
        .map(|item| {
            if !item.track_id.is_empty() && !item.track_id.starts_with("direct:") {
                item.track_id.clone()
            } else {
                item.path.clone()
            }
        })
        .collect();

    if targets.is_empty() {
        load_initial_queue(win, db, state);
        return;
    }

    if let Ok(tracks) = resolve_targets(db, &targets) {
        if !tracks.is_empty() {
            let idx = snap
                .status
                .playback
                .current_index
                .unwrap_or(0)
                .min(tracks.len().saturating_sub(1));
            let was_playing = snap.status.playback.state == PlaybackState::Playing;
            let was_paused = snap.status.playback.state == PlaybackState::Paused;
            if state.engine.load_queue(tracks, idx, was_playing).is_ok() {
                let pos = snap.status.playback.position_seconds;
                if pos > 0.25 && (was_playing || was_paused) {
                    let _ = state.engine.seek(pos);
                }
                if was_paused {
                    let _ = state.engine.pause();
                }
                sync_playback_to_ui(win, state);
                refresh_active_view(win, state);
                return;
            }
        }
    }
    load_initial_queue(win, db, state);
}

fn load_initial_queue(win: &MainWindow, _db: &LibraryDb, state: &mut UiState) {
    if !state.all_tracks.is_empty() {
        let initial: Vec<TrackRecord> = state.all_tracks.iter().take(200).cloned().collect();
        let _ = state.engine.load_queue(initial, 0, false);
        sync_playback_to_ui(win, state);
    } else {
        apply_empty_deck(win, state);
    }
    refresh_active_view(win, state);
}

fn apply_empty_deck(win: &MainWindow, state: &UiState) {
    win.set_playing(false);
    win.set_radio_on_air(false);
    win.set_has_cover(false);
    win.set_track_title("No track loaded".into());
    win.set_track_artist(
        if state.all_tracks.is_empty() {
            "Open a folder to scan music"
        } else {
            "Select an album, song, or playlist"
        }
        .into(),
    );
    win.set_progress(0.0);
    win.set_duration_seconds(0.0);
    win.set_elapsed_text("0:00".into());
    win.set_total_text("0:00".into());
    win.set_is_hi_res(false);
    win.set_format_name("—".into());
    let dev = state
        .configured_device
        .as_deref()
        .unwrap_or(state.default_device_name.as_str());
    win.set_format_details_and_device(SharedString::from(dev));
    win.set_queue_runtime_text("0 tracks · 0:00".into());
    win.set_queue_runtime_compact("0:00".into());
}

fn sync_playback_to_ui(win: &MainWindow, state: &mut UiState) {
    let status = state.engine.status();
    match state.engine.observed_default_device() {
        DefaultDeviceProbe::Device(dev) => {
            if state.default_device_name != dev.name {
                state.default_device_name = dev.name;
                start_output_devices_refresh(state);
            }
        }
        DefaultDeviceProbe::NoDevice => {
            if state.default_device_name != "System default" {
                state.default_device_name = "System default".to_string();
                start_output_devices_refresh(state);
            }
        }
        DefaultDeviceProbe::Unavailable => {}
    }
    if let Some(tray) = &state.tray {
        let is_playing = status.state == PlaybackState::Playing;
        if state.last_tray_playing != is_playing {
            tray.set_playing(is_playing);
            state.last_tray_playing = is_playing;
        }
        let tip = format_tray_tooltip(&status);
        if state.last_tray_tooltip != tip {
            tray.set_tray_tooltip(SharedString::from(tip.as_str()));
            state.last_tray_tooltip = tip;
        }
    }
    if let Some(tb) = &mut state.taskbar_toolbar {
        tb.sync_state(TaskbarMediaState {
            playing: status.state == PlaybackState::Playing,
            has_track: status.current_track.is_some(),
        });
    }
    win.set_exclusive_refused(status.is_exclusive_refused());

    let dev_label = status
        .output_device_name
        .as_deref()
        .or(state.configured_device.as_deref())
        .unwrap_or(state.default_device_name.as_str());

    let runtime_compact = format_duration_long(status.queue_duration_seconds);
    let runtime_full = format!(
        "{} {} · {}",
        status.queue_count,
        if status.queue_count == 1 { "track" } else { "tracks" },
        runtime_compact
    );
    win.set_queue_runtime_text(SharedString::from(runtime_full));
    win.set_queue_runtime_compact(SharedString::from(runtime_compact));

    let Some(active) = status.current_track.clone() else {
        win.set_playing(false);
        win.set_radio_on_air(status.is_radio);
        win.set_is_hi_res(false);
        win.set_format_name("—".into());
        win.set_format_details_and_device(SharedString::from(dev_label));
        return;
    };

    win.set_playing(status.state == PlaybackState::Playing);
    win.set_radio_on_air(status.is_radio);
    win.set_prev_restarts(previous_restarts(
        status.position_seconds,
        status.current_index,
        status.repeat,
        status.is_radio,
    ));
    win.set_elapsed_text(SharedString::from(format_duration(status.position_seconds)));
    win.set_total_text(SharedString::from(format_duration(status.duration_seconds)));
    win.set_duration_seconds(status.duration_seconds as f32);
    let prog = if status.duration_seconds > 0.0 {
        (status.position_seconds / status.duration_seconds).clamp(0.0, 1.0) as f32
    } else {
        0.0
    };
    win.set_progress(prog);

    // Bottom status bar: MusicSpin TrackFormat + output device name
    let tf = TrackFormat::from_track(&active);
    win.set_is_hi_res(tf.is_hi_res);
    win.set_format_name(SharedString::from(tf.name.as_str()));
    let details_and_dev = if tf.details.is_empty() {
        dev_label.to_string()
    } else {
        format!("{}  ·  {}", tf.details, dev_label)
    };
    win.set_format_details_and_device(SharedString::from(details_and_dev));

    let queue_sig = (status.queue_count, status.current_index, status.is_radio);
    let track_changed = state.last_track_id.as_deref() != Some(active.id.as_str());
    let queue_changed = state.last_queue_sig != queue_sig;

    if track_changed {
        state.last_track_id = Some(active.id.clone());
        win.set_track_title(SharedString::from(active.title.as_str()));
        win.set_track_artist(SharedString::from(active.artist.as_str()));
        if status.is_radio {
            win.set_radio_pool_text(SharedString::from(format!(
                "{} tracks",
                status.radio_pool_count
            )));
        }

        match covers::load_or_cache_cover(
            &state.covers_dir,
            &active.album_id,
            Path::new(&active.path),
        ) {
            Ok(Some(decoded)) => {
                let img = rgba_to_slint_image(&decoded.rgba, decoded.width, decoded.height);
                win.set_cover_image(img);
                win.set_has_cover(true);
                state.current_accent = decoded.accent;
                state.current_cover_path = Some(decoded.cache_path);
                state.current_cover_rgba = Some((decoded.rgba, decoded.width, decoded.height));
            }
            _ => {
                win.set_has_cover(false);
                state.current_accent = AccentPalette::default();
                state.current_cover_path = None;
                state.current_cover_rgba = None;
            }
        }
        update_disc_blur_cache(win, state);
        apply_accent_to_ui(win, state.current_accent);
    }

    if let Some(mc) = &mut state.media_controls {
        mc.sync_state(&status, state.current_cover_path.as_deref());
    }

    if track_changed || queue_changed {
        state.last_queue_sig = queue_sig;
        refresh_active_view(win, state);
    }
}

fn reset_list_scrolls(win: &MainWindow, state: &mut UiState) {
    state.queue_scroll_y = 0.0;
    state.albums_scroll_y = 0.0;
    state.songs_scroll_y = 0.0;
    state.favs_scroll_y = 0.0;
    win.set_queue_scroll_y(0.0);
    win.set_albums_scroll_y(0.0);
    win.set_songs_scroll_y(0.0);
    win.set_favorites_scroll_y(0.0);
}

/// Computes the half-open `[start, end)` row range to materialize inside a virtualized `Flickable`.
pub(crate) fn visible_window_range(
    total_len: usize,
    scroll_y_px: f32,
    viewport_h_px: f32,
    stride_px: f32,
    overscan: usize,
) -> (usize, usize) {
    if total_len == 0 || stride_px <= 0.0 {
        return (0, 0);
    }
    let max_scroll = ((total_len as f32) * stride_px - viewport_h_px).max(0.0);
    let clamped_y = scroll_y_px.clamp(0.0, max_scroll);
    let first_visible = (clamped_y / stride_px).floor() as usize;
    let visible_rows = (viewport_h_px / stride_px).ceil() as usize + 1;
    let start = first_visible.saturating_sub(overscan);
    let end = (first_visible + visible_rows + overscan).min(total_len);
    (start.min(end), end)
}

/// True only when the main window is actually visible on screen and not minimized.
fn is_window_active_for_animation(win: &MainWindow) -> bool {
    let w = win.window();
    if !w.is_visible() || w.is_minimized() {
        return false;
    }
    let winit_minimized = w
        .with_winit_window(|ww| ww.is_minimized().unwrap_or(false))
        .unwrap_or(false);
    !winit_minimized
}

/// Returns whether the active disc visual should rotate on this animation tick.
/// Never runs when minimized/hidden, when `spin_enabled` is false, when Jewel case is active, or when paused.
pub(crate) fn should_spin_disc(
    window_active: bool,
    spin_enabled: bool,
    jewel_case_active: bool,
    playing: bool,
) -> bool {
    window_active && spin_enabled && !jewel_case_active && playing
}

/// Returns whether the 60 FPS animation timer should be running at all.
/// Stays active during brief coast-down (`current_rpm > 0.0`) and stops immediately once at standstill.
pub(crate) fn should_run_animation_timer(
    window_active: bool,
    spin_enabled: bool,
    jewel_case_active: bool,
    playing: bool,
    current_rpm: f64,
    marquee_overflowing: bool,
) -> bool {
    let spinning_or_coasting = window_active
        && spin_enabled
        && !jewel_case_active
        && (playing || (current_rpm.is_finite() && current_rpm > 0.0));
    window_active && (spinning_or_coasting || marquee_overflowing)
}

const SPINDLE_ACCEL_TAU_SECS: f64 = 0.18;
const SPINDLE_DECEL_TAU_SECS: f64 = 0.22;
const SPINDLE_FRICTION_RPM_PER_SEC: f64 = 1.8;
const SPINDLE_STOP_EPSILON_RPM: f64 = 0.15;
const SPINDLE_TARGET_EPSILON_RPM: f64 = 0.05;

/// Advances physical CD spindle rotational speed toward `target_rpm` with frame-rate-independent
/// DC motor spin-up and damped bearing coast-down. Preserves continuous velocity under rapid Play/Stop toggling.
pub(crate) fn step_spindle_rpm(current_rpm: f64, target_rpm: f64, dt_secs: f64) -> f64 {
    let cur = if current_rpm.is_finite() {
        current_rpm.max(0.0)
    } else {
        0.0
    };
    let target = if target_rpm.is_finite() {
        target_rpm.max(0.0)
    } else {
        0.0
    };
    if !dt_secs.is_finite() || dt_secs <= 0.0 {
        return cur;
    }
    if (target - cur).abs() <= SPINDLE_TARGET_EPSILON_RPM {
        return if target <= SPINDLE_STOP_EPSILON_RPM {
            0.0
        } else {
            target
        };
    }

    if target > cur {
        let alpha = 1.0 - (-dt_secs / SPINDLE_ACCEL_TAU_SECS).exp();
        let next = cur + (target - cur) * alpha;
        if target - next <= SPINDLE_TARGET_EPSILON_RPM {
            target
        } else {
            next
        }
    } else {
        let decay = (-dt_secs / SPINDLE_DECEL_TAU_SECS).exp();
        let next = if target <= 0.0 {
            let v_inf = SPINDLE_FRICTION_RPM_PER_SEC * SPINDLE_DECEL_TAU_SECS;
            let raw = (cur + v_inf) * decay - v_inf;
            if raw <= SPINDLE_STOP_EPSILON_RPM {
                0.0
            } else {
                raw
            }
        } else {
            let raw = target + (cur - target) * decay;
            if raw - target <= SPINDLE_TARGET_EPSILON_RPM {
                target
            } else {
                raw
            }
        };
        next.max(target)
    }
}

/// Advances disc angle directly at the configured `rpm` (1–500 RPM) using actual wall-clock delta time.
pub(crate) fn advance_disc_angle(current_deg: f32, rpm: f64, dt_secs: f64) -> f32 {
    if !dt_secs.is_finite() || dt_secs <= 0.0 || !rpm.is_finite() || rpm <= 0.0 {
        return current_deg;
    }
    let deg_per_sec = (rpm / 60.0) * 360.0;
    (current_deg + (deg_per_sec * dt_secs) as f32).rem_euclid(360.0)
}

fn push_queue_window(win: &MainWindow, state: &mut UiState, force: bool) {
    let total = state.cached_queue_rows.len();
    let max_scroll = ((total as f32) * QUEUE_ROW_STRIDE - LIST_VIEWPORT_H).max(0.0);
    if state.queue_scroll_y > max_scroll {
        state.queue_scroll_y = max_scroll;
        win.set_queue_scroll_y(-max_scroll);
    }
    let range = visible_window_range(
        total,
        state.queue_scroll_y,
        LIST_VIEWPORT_H,
        QUEUE_ROW_STRIDE,
        WINDOW_OVERSCAN,
    );
    if !force && range == state.queue_window {
        return;
    }
    state.queue_window = range;
    let slice = state.cached_queue_rows[range.0..range.1].to_vec();
    win.set_queue_total_rows(total as i32);
    win.set_queue_tracks(ModelRc::new(VecModel::from(slice)));
}

fn push_album_window(win: &MainWindow, state: &mut UiState, force: bool) {
    let total = state.cached_album_rows.len();
    let max_scroll = ((total as f32) * ALBUM_ROW_STRIDE - LIST_VIEWPORT_H).max(0.0);
    if state.albums_scroll_y > max_scroll {
        state.albums_scroll_y = max_scroll;
        win.set_albums_scroll_y(-max_scroll);
    }
    let range = visible_window_range(
        total,
        state.albums_scroll_y,
        LIST_VIEWPORT_H,
        ALBUM_ROW_STRIDE,
        WINDOW_OVERSCAN,
    );
    if !force && range == state.albums_window {
        return;
    }
    state.albums_window = range;

    // Resolve thumbnails lazily ONLY for visible rows in [range.0..range.1]
    let rows_snapshot: Vec<GroupedRow<AlbumSummary>> =
        state.cached_album_rows[range.0..range.1].to_vec();
    let mut items = Vec::with_capacity(rows_snapshot.len());
    for (offset, row) in rows_snapshot.into_iter().enumerate() {
        let row_index = (range.0 + offset) as i32;
        match row {
            GroupedRow::Header(label) => {
                items.push(AlbumListItem {
                    row_index,
                    album_id: SharedString::new(),
                    title: SharedString::from(label),
                    subtitle: SharedString::new(),
                    has_cover: false,
                    cover: Image::default(),
                    is_header: true,
                });
            }
            GroupedRow::Item(al) => {
                let cover_opt =
                    get_or_request_album_thumb(state, &al.album_id, &al.representative_path);
                let mut sub = al.album_artist.clone();
                if let Some(y) = al.year {
                    sub.push_str(&format!(" · {y}"));
                }
                sub.push_str(&format!(
                    " · {} {}",
                    al.track_count,
                    if al.track_count == 1 { "track" } else { "tracks" }
                ));
                items.push(AlbumListItem {
                    row_index,
                    album_id: SharedString::from(al.album_id.as_str()),
                    title: SharedString::from(al.title.as_str()),
                    subtitle: SharedString::from(sub),
                    has_cover: cover_opt.is_some(),
                    cover: cover_opt.unwrap_or_default(),
                    is_header: false,
                });
            }
        }
    }
    win.set_albums_total_rows(total as i32);
    win.set_albums_list(ModelRc::new(VecModel::from(items)));
}

fn push_songs_window(win: &MainWindow, state: &mut UiState, force: bool) {
    let total = state.cached_song_rows.len();
    let max_scroll = ((total as f32) * SONG_ROW_STRIDE - LIST_VIEWPORT_H).max(0.0);
    if state.songs_scroll_y > max_scroll {
        state.songs_scroll_y = max_scroll;
        win.set_songs_scroll_y(-max_scroll);
    }
    let range = visible_window_range(
        total,
        state.songs_scroll_y,
        LIST_VIEWPORT_H,
        SONG_ROW_STRIDE,
        WINDOW_OVERSCAN,
    );
    if !force && range == state.songs_window {
        return;
    }
    state.songs_window = range;
    let slice = state.cached_song_rows[range.0..range.1].to_vec();
    win.set_songs_total_rows(total as i32);
    win.set_songs_list(ModelRc::new(VecModel::from(slice)));
}

fn push_favorites_window(win: &MainWindow, state: &mut UiState, force: bool) {
    let total = state.cached_fav_rows.len();
    let max_scroll = ((total as f32) * SONG_ROW_STRIDE - LIST_VIEWPORT_H).max(0.0);
    if state.favs_scroll_y > max_scroll {
        state.favs_scroll_y = max_scroll;
        win.set_favorites_scroll_y(-max_scroll);
    }
    let range = visible_window_range(
        total,
        state.favs_scroll_y,
        LIST_VIEWPORT_H,
        SONG_ROW_STRIDE,
        WINDOW_OVERSCAN,
    );
    if !force && range == state.favs_window {
        return;
    }
    state.favs_window = range;
    let slice = state.cached_fav_rows[range.0..range.1].to_vec();
    win.set_favorites_total_rows(total as i32);
    win.set_favorites_list(ModelRc::new(VecModel::from(slice)));
}

fn refresh_active_view(win: &MainWindow, state: &mut UiState) {
    let q = state.search_query.trim().to_lowercase();
    let opts = state.list_options;
    let is_filtered = !q.is_empty() || opts.filter_mode != 0;
    let status = state.engine.status();
    let active_track_id = status.current_track.as_ref().map(|t| t.id.as_str());

    match state.view_mode {
        0 | 5 => {
            let title = if state.view_mode == 5 && status.is_radio {
                status
                    .radio_description
                    .unwrap_or_else(|| "Whole library".to_string())
            } else if state.view_mode == 5 {
                "Radio".to_string()
            } else {
                "Queue".to_string()
            };
            win.set_panel_header_title(SharedString::from(title));
            win.set_view_count_text("".into());

            let visible = state.engine.visible_queue();
            let active_idx = status.current_index.unwrap_or(0);
            let mut items = Vec::new();
            for (i, (t, is_pick)) in visible.iter().enumerate() {
                if !q.is_empty() && !track_matches_query(t, &q) {
                    continue;
                }
                if !track_matches_filter(t, opts.filter_mode, &state.favorite_ids) {
                    continue;
                }
                let row_index = items.len() as i32;
                items.push(QueueTrackItem {
                    row_index,
                    track_id: SharedString::from(t.id.as_str()),
                    index_label: SharedString::from(format!("{:02}", i + 1)),
                    title: SharedString::from(t.title.as_str()),
                    artist: SharedString::from(t.artist.as_str()),
                    duration: SharedString::from(format_duration(t.duration_seconds)),
                    active: if status.is_radio { i == 0 } else { i == active_idx },
                    dimmed: *is_pick,
                    favorite: state.favorite_ids.contains(&t.id),
                    queue_index: i as i32,
                });
            }
            state.cached_queue_rows = items;
            push_queue_window(win, state, true);
        }
        1 => {
            win.set_panel_header_title("Albums".into());
            let total = state.all_albums.len();
            let albums = prepare_albums(
                &state.all_albums,
                &state.search_query,
                opts,
                &state.lossless_albums,
                &state.favorite_albums,
            );
            win.set_view_count_text(SharedString::from(format_count(
                albums.len(),
                total,
                is_filtered,
            )));
            state.cached_album_rows = group_albums(albums, opts.group_by);
            push_album_window(win, state, true);
        }
        2 => {
            win.set_panel_header_title("All songs".into());
            let total = state.all_tracks.len();
            let prepared = prepare_tracks(
                &state.all_tracks,
                &state.search_query,
                opts,
                &state.favorite_ids,
            );
            win.set_view_count_text(SharedString::from(format_count(
                prepared.len(),
                total,
                is_filtered,
            )));
            state.cached_song_rows = build_song_list_items(
                group_tracks(prepared, opts.group_by),
                &state.favorite_ids,
                active_track_id,
                false,
            );
            push_songs_window(win, state, true);
        }
        3 => {
            win.set_panel_header_title("Playlists".into());
            let total = state.all_playlists.len();
            let filtered = prepare_playlists(&state.all_playlists, &state.search_query, opts);
            win.set_view_count_text(SharedString::from(format_count(
                filtered.len(),
                total,
                !q.is_empty(),
            )));
            let items: Vec<PlaylistListItem> = filtered
                .into_iter()
                .map(|p| PlaylistListItem {
                    playlist_id: SharedString::from(p.id.as_str()),
                    name: SharedString::from(p.name.as_str()),
                    subtitle: SharedString::from(format!(
                        "{} {} · {}",
                        p.track_count,
                        if p.track_count == 1 { "track" } else { "tracks" },
                        format_duration_long(p.duration_seconds)
                    )),
                })
                .collect();
            win.set_playlists_list(ModelRc::new(VecModel::from(items)));
        }
        4 => {
            win.set_panel_header_title("Favorites".into());
            let total = state.favorite_tracks.len();
            let prepared = prepare_tracks(
                &state.favorite_tracks,
                &state.search_query,
                opts,
                &state.favorite_ids,
            );
            win.set_view_count_text(SharedString::from(format_count(
                prepared.len(),
                total,
                is_filtered,
            )));
            state.cached_fav_rows = build_song_list_items(
                group_tracks(prepared, opts.group_by),
                &state.favorite_ids,
                active_track_id,
                true,
            );
            push_favorites_window(win, state, true);
        }
        _ => {}
    }
}

fn build_song_list_items(
    rows: Vec<GroupedRow<TrackRecord>>,
    favorite_ids: &HashSet<String>,
    active_track_id: Option<&str>,
    force_favorite: bool,
) -> Vec<SongListItem> {
    rows.into_iter()
        .enumerate()
        .map(|(idx, row)| match row {
            GroupedRow::Header(label) => SongListItem {
                row_index: idx as i32,
                track_id: SharedString::new(),
                title: SharedString::from(label),
                subtitle: SharedString::new(),
                duration: SharedString::new(),
                favorite: false,
                active: false,
                is_header: true,
            },
            GroupedRow::Item(t) => SongListItem {
                row_index: idx as i32,
                track_id: SharedString::from(t.id.as_str()),
                title: SharedString::from(t.title.as_str()),
                subtitle: SharedString::from(format!("{} · {}", t.artist, t.album)),
                duration: SharedString::from(format_duration(t.duration_seconds)),
                favorite: force_favorite || favorite_ids.contains(&t.id),
                active: active_track_id == Some(t.id.as_str()),
                is_header: false,
            },
        })
        .collect()
}

fn drain_ready_thumbs(win: &MainWindow, state: &mut UiState) {
    let mut updated = false;
    for _ in 0..24 {
        let Ok(res) = state.thumb_rx.try_recv() else {
            break;
        };
        state.thumb_pending.remove(&res.album_id);
        let img = res.rgba.map(|(rgba, w, h)| rgba_to_slint_image(&rgba, w, h));
        state.thumb_cache.insert(res.album_id, img);
        updated = true;
    }
    if updated && state.view_mode == 1 {
        push_album_window(win, state, true);
    }
}

fn get_or_request_album_thumb(state: &mut UiState, album_id: &str, sample_path: &str) -> Option<Image> {
    if let Some(cached) = state.thumb_cache.get(album_id) {
        return cached.clone();
    }
    if state.thumb_pending.insert(album_id.to_string()) {
        let _ = state.thumb_tx.send(ThumbReq {
            album_id: album_id.to_string(),
            sample_path: PathBuf::from(sample_path),
        });
    }
    None
}

fn rgba_to_slint_image(rgba: &[u8], width: u32, height: u32) -> Image {
    let buffer = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(rgba, width, height);
    Image::from_rgba8(buffer)
}

/// Precomputes and caches the rotationally motion-blurred disc image for the active cover
/// and current 5 RPM speed bucket. Recomputed only when the cover or speed bucket changes,
/// keeping 60 FPS playback at zero extra CPU cost.
fn update_disc_blur_cache(win: &MainWindow, state: &mut UiState) {
    let Some(bucket) = covers::blur_rpm_bucket(state.spin_speed_rpm) else {
        if state.cached_blur_key.is_some() || win.get_has_disc_blur() {
            state.cached_blur_key = None;
            win.set_has_disc_blur(false);
        }
        return;
    };

    let key = (state.current_cover_path.clone(), bucket);
    if state.cached_blur_key.as_ref() == Some(&key) {
        return;
    }

    let src = state
        .current_cover_rgba
        .as_ref()
        .or(state.fallback_cover_rgba.as_ref());
    if let Some((rgba, w, h)) = src {
        if let Some((blurred, bw, bh)) =
            covers::build_rotational_blur_rgba(rgba, *w, *h, f64::from(bucket))
        {
            win.set_disc_blur_image(rgba_to_slint_image(&blurred, bw, bh));
            win.set_has_disc_blur(true);
            state.cached_blur_key = Some(key);
            return;
        }
    }

    state.cached_blur_key = None;
    win.set_has_disc_blur(false);
}

/// MusicSpin-parity ping-pong marquee offset in pixels.
/// Rests at `0`, pans forward to `overflow_px` at `speed_px_per_sec`,
/// rests at `overflow_px`, then pans back to `0` and repeats.
pub(crate) fn marquee_offset(
    elapsed_secs: f64,
    overflow_px: f32,
    speed_px_per_sec: f32,
    rest_secs: f64,
) -> f32 {
    if overflow_px <= 0.5 || speed_px_per_sec <= 0.0 || elapsed_secs <= 0.0 {
        return 0.0;
    }
    let rest = rest_secs.max(0.0);
    let travel = f64::from(overflow_px) / f64::from(speed_px_per_sec);
    let half = rest + travel;
    let cycle = half * 2.0;
    if cycle <= 0.0 {
        return 0.0;
    }
    let t = elapsed_secs % cycle;
    if t < rest {
        0.0
    } else if t < half {
        ((t - rest) * f64::from(speed_px_per_sec)) as f32
    } else if t < half + rest {
        overflow_px
    } else {
        ((cycle - t) * f64::from(speed_px_per_sec)) as f32
    }
}

fn cmp_ci(a: &str, b: &str) -> std::cmp::Ordering {
    a.to_lowercase().cmp(&b.to_lowercase())
}

fn cmp_opt_year(a: Option<i32>, b: Option<i32>, desc: bool) -> std::cmp::Ordering {
    match (a, b) {
        (Some(ya), Some(yb)) => {
            if desc {
                yb.cmp(&ya)
            } else {
                ya.cmp(&yb)
            }
        }
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    }
}

fn non_empty_or(value: &str, fallback: &str) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

fn first_letter_group(title: &str) -> String {
    match title.trim().chars().next() {
        Some(c) if c.is_ascii_alphabetic() => c.to_ascii_uppercase().to_string(),
        Some(c) if c.is_alphabetic() => c.to_uppercase().to_string(),
        _ => "#".to_string(),
    }
}

fn is_unknown_group_sentinel(label: &str) -> bool {
    matches!(
        label,
        "Unknown artist" | "Unknown album" | "No year" | "Unknown genre" | "#"
    )
}

fn compare_group_labels(a: &str, b: &str, group_by: i32) -> std::cmp::Ordering {
    let a_unk = is_unknown_group_sentinel(a);
    let b_unk = is_unknown_group_sentinel(b);
    match (a_unk, b_unk) {
        (true, false) => return std::cmp::Ordering::Greater,
        (false, true) => return std::cmp::Ordering::Less,
        (true, true) => return std::cmp::Ordering::Equal,
        (false, false) => {}
    }
    if group_by == 3 {
        if let (Ok(ya), Ok(yb)) = (a.parse::<i32>(), b.parse::<i32>()) {
            return ya.cmp(&yb);
        }
    }
    cmp_ci(a, b)
}

pub(crate) fn track_matches_filter(
    t: &TrackRecord,
    filter_mode: i32,
    favorites: &HashSet<String>,
) -> bool {
    match filter_mode {
        1 => t.is_hi_res,
        2 => t.is_lossless,
        3 => favorites.contains(&t.id),
        _ => true,
    }
}

pub(crate) fn track_group_label(t: &TrackRecord, group_by: i32) -> Option<String> {
    match group_by {
        1 => Some(non_empty_or(&t.artist, "Unknown artist")),
        2 => Some(non_empty_or(&t.album, "Unknown album")),
        3 => Some(
            t.year
                .map(|y| y.to_string())
                .unwrap_or_else(|| "No year".to_string()),
        ),
        4 => Some(
            t.genre
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("Unknown genre")
                .to_string(),
        ),
        _ => None,
    }
}

fn compare_tracks(a: &TrackRecord, b: &TrackRecord, sort_by: i32, sort_desc: bool) -> std::cmp::Ordering {
    if sort_by == 3 {
        return cmp_opt_year(a.year, b.year, sort_desc).then_with(|| cmp_ci(&a.title, &b.title));
    }
    let ord = match sort_by {
        1 => cmp_ci(&a.artist, &b.artist)
            .then_with(|| cmp_ci(&a.album, &b.album))
            .then_with(|| a.track_number.cmp(&b.track_number))
            .then_with(|| cmp_ci(&a.title, &b.title)),
        2 => cmp_ci(&a.album, &b.album)
            .then_with(|| a.disc_number.cmp(&b.disc_number))
            .then_with(|| a.track_number.cmp(&b.track_number))
            .then_with(|| cmp_ci(&a.title, &b.title)),
        4 => a
            .duration_seconds
            .total_cmp(&b.duration_seconds)
            .then_with(|| cmp_ci(&a.title, &b.title)),
        _ => cmp_ci(&a.title, &b.title).then_with(|| cmp_ci(&a.artist, &b.artist)),
    };
    if sort_desc {
        ord.reverse()
    } else {
        ord
    }
}

pub(crate) fn prepare_tracks(
    tracks: &[TrackRecord],
    query: &str,
    opts: ListOptions,
    favorites: &HashSet<String>,
) -> Vec<TrackRecord> {
    let q = query.trim().to_lowercase();
    let mut out: Vec<TrackRecord> = tracks
        .iter()
        .filter(|t| {
            (q.is_empty() || track_matches_query(t, &q))
                && track_matches_filter(t, opts.filter_mode, favorites)
        })
        .cloned()
        .collect();

    out.sort_by(|a, b| {
        if opts.group_by != 0 {
            let ga = track_group_label(a, opts.group_by).unwrap_or_default();
            let gb = track_group_label(b, opts.group_by).unwrap_or_default();
            let g_ord = compare_group_labels(&ga, &gb, opts.group_by);
            if g_ord != std::cmp::Ordering::Equal {
                return g_ord;
            }
        }
        compare_tracks(a, b, opts.sort_by, opts.sort_desc)
    });
    out
}

pub(crate) fn group_tracks(
    tracks: Vec<TrackRecord>,
    group_by: i32,
) -> Vec<GroupedRow<TrackRecord>> {
    if group_by == 0 {
        return tracks.into_iter().map(GroupedRow::Item).collect();
    }
    let mut rows = Vec::with_capacity(tracks.len() + 8);
    let mut current_key: Option<String> = None;
    for t in tracks {
        let label = track_group_label(&t, group_by).unwrap_or_default();
        let key = label.to_lowercase();
        if current_key.as_deref() != Some(key.as_str()) {
            rows.push(GroupedRow::Header(label.to_uppercase()));
            current_key = Some(key);
        }
        rows.push(GroupedRow::Item(t));
    }
    rows
}

pub(crate) fn album_matches_filter(
    a: &AlbumSummary,
    filter_mode: i32,
    lossless_albums: &HashSet<String>,
    fav_albums: &HashSet<String>,
) -> bool {
    match filter_mode {
        1 => a.is_hi_res,
        2 => lossless_albums.contains(&a.album_id),
        3 => fav_albums.contains(&a.album_id),
        _ => true,
    }
}

pub(crate) fn album_group_label(a: &AlbumSummary, group_by: i32) -> Option<String> {
    match group_by {
        1 => Some(non_empty_or(&a.album_artist, "Unknown artist")),
        2 => Some(first_letter_group(&a.title)),
        3 => Some(
            a.year
                .map(|y| y.to_string())
                .unwrap_or_else(|| "No year".to_string()),
        ),
        4 => Some(
            a.genre
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("Unknown genre")
                .to_string(),
        ),
        _ => None,
    }
}

fn compare_albums(a: &AlbumSummary, b: &AlbumSummary, sort_by: i32, sort_desc: bool) -> std::cmp::Ordering {
    if sort_by == 3 {
        return cmp_opt_year(a.year, b.year, sort_desc).then_with(|| cmp_ci(&a.title, &b.title));
    }
    let ord = match sort_by {
        1 => cmp_ci(&a.album_artist, &b.album_artist).then_with(|| cmp_ci(&a.title, &b.title)),
        4 => a
            .duration_seconds
            .total_cmp(&b.duration_seconds)
            .then_with(|| cmp_ci(&a.title, &b.title)),
        _ => cmp_ci(&a.title, &b.title).then_with(|| cmp_ci(&a.album_artist, &b.album_artist)),
    };
    if sort_desc {
        ord.reverse()
    } else {
        ord
    }
}

pub(crate) fn prepare_albums(
    albums: &[AlbumSummary],
    query: &str,
    opts: ListOptions,
    lossless_albums: &HashSet<String>,
    fav_albums: &HashSet<String>,
) -> Vec<AlbumSummary> {
    let q = query.trim().to_lowercase();
    let mut out: Vec<AlbumSummary> = albums
        .iter()
        .filter(|a| {
            let query_ok = q.is_empty()
                || a.title.to_lowercase().contains(&q)
                || a.album_artist.to_lowercase().contains(&q)
                || a.year.map(|y| y.to_string().contains(&q)).unwrap_or(false)
                || a.genre
                    .as_deref()
                    .map(|g| g.to_lowercase().contains(&q))
                    .unwrap_or(false);
            query_ok && album_matches_filter(a, opts.filter_mode, lossless_albums, fav_albums)
        })
        .cloned()
        .collect();

    out.sort_by(|a, b| {
        if opts.group_by != 0 {
            let ga = album_group_label(a, opts.group_by).unwrap_or_default();
            let gb = album_group_label(b, opts.group_by).unwrap_or_default();
            let g_ord = compare_group_labels(&ga, &gb, opts.group_by);
            if g_ord != std::cmp::Ordering::Equal {
                return g_ord;
            }
        }
        compare_albums(a, b, opts.sort_by, opts.sort_desc)
    });
    out
}

pub(crate) fn group_albums(
    albums: Vec<AlbumSummary>,
    group_by: i32,
) -> Vec<GroupedRow<AlbumSummary>> {
    if group_by == 0 {
        return albums.into_iter().map(GroupedRow::Item).collect();
    }
    let mut rows = Vec::with_capacity(albums.len() + 8);
    let mut current_key: Option<String> = None;
    for al in albums {
        let label = album_group_label(&al, group_by).unwrap_or_default();
        let key = label.to_lowercase();
        if current_key.as_deref() != Some(key.as_str()) {
            rows.push(GroupedRow::Header(label.to_uppercase()));
            current_key = Some(key);
        }
        rows.push(GroupedRow::Item(al));
    }
    rows
}

pub(crate) fn prepare_playlists(
    playlists: &[PlaylistSummary],
    query: &str,
    opts: ListOptions,
) -> Vec<PlaylistSummary> {
    let q = query.trim().to_lowercase();
    let mut out: Vec<PlaylistSummary> = playlists
        .iter()
        .filter(|p| q.is_empty() || p.name.to_lowercase().contains(&q))
        .cloned()
        .collect();
    out.sort_by(|a, b| {
        let ord = if opts.sort_by == 4 {
            a.duration_seconds
                .total_cmp(&b.duration_seconds)
                .then_with(|| cmp_ci(&a.name, &b.name))
        } else {
            cmp_ci(&a.name, &b.name)
        };
        if opts.sort_desc {
            ord.reverse()
        } else {
            ord
        }
    });
    out
}

fn track_matches_query(t: &TrackRecord, q_lower: &str) -> bool {
    t.title.to_lowercase().contains(q_lower)
        || t.artist.to_lowercase().contains(q_lower)
        || t.album.to_lowercase().contains(q_lower)
        || t.genre
            .as_deref()
            .map(|g| g.to_lowercase().contains(q_lower))
            .unwrap_or(false)
}

fn format_count(shown: usize, total: usize, filtered: bool) -> String {
    if filtered {
        format!("{shown} / {total}")
    } else {
        total.to_string()
    }
}

fn apply_accent_to_ui(win: &MainWindow, palette: AccentPalette) {
    let rgb: Rgb = if win.get_dark_theme() {
        palette.dark
    } else {
        palette.light
    };
    win.set_accent(Color::from_rgb_u8(rgb.r, rgb.g, rgb.b));
}

fn format_duration(seconds: f64) -> String {
    if seconds <= 0.0 {
        return "0:00".to_string();
    }
    let total = seconds.round() as u64;
    format!("{}:{:02}", total / 60, total % 60)
}

fn format_duration_long(seconds: f64) -> String {
    if seconds <= 0.0 {
        return "0:00".to_string();
    }
    let total = seconds.round() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

fn same_skin_dir(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

fn push_skin_dir(dirs: &mut Vec<PathBuf>, dir: PathBuf) {
    dirs.retain(|existing| !same_skin_dir(existing, &dir));
    dirs.push(dir);
}

fn skin_search_dirs(data_dir: &DataDirectory) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    #[cfg(debug_assertions)]
    {
        let repo_skins = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../skins");
        if repo_skins.is_dir() {
            push_skin_dir(&mut dirs, repo_skins);
        }
    }
    push_skin_dir(&mut dirs, data_dir.bundled_skins_dir());
    push_skin_dir(&mut dirs, data_dir.user_skins_dir());
    dirs
}

fn load_svg_image(path: &Path) -> Option<Image> {
    let bytes = std::fs::read(path).ok()?;
    Image::load_from_svg_data(&bytes).ok()
}

fn apply_disc_skin_to_ui(win: &MainWindow, state: &UiState, selected_id: Option<&str>) {
    let is_jewel_case = selected_id
        .map(|id| id.eq_ignore_ascii_case(JEWEL_CASE_SKIN_ID))
        .unwrap_or(false);
    let resolved = if is_jewel_case {
        None
    } else {
        selected_id.and_then(|id| find_skin_by_id(&state.available_skins, id))
    };
    let active_id = resolved.map(|s| s.id());

    let mut options = Vec::with_capacity(state.available_skins.len() + 2);
    options.push(SkinOptionItem {
        id: SharedString::new(),
        label: SharedString::from("Full disc"),
        selected: !is_jewel_case && active_id.is_none(),
    });
    options.push(SkinOptionItem {
        id: SharedString::from(JEWEL_CASE_SKIN_ID),
        label: SharedString::from("Jewel case"),
        selected: is_jewel_case,
    });
    for skin in &state.available_skins {
        options.push(SkinOptionItem {
            id: SharedString::from(skin.id()),
            label: SharedString::from(skin.name()),
            selected: active_id == Some(skin.id()),
        });
    }
    win.set_skin_options(ModelRc::new(VecModel::from(options)));

    if is_jewel_case {
        win.set_skin_active(false);
        win.set_jewel_case_active(true);
        win.set_skin_has_sheen(false);
        win.set_skin_has_lid(false);
        win.set_disc_angle(0.0);
        win.set_skin_selected_label(SharedString::from("Jewel case"));
        return;
    }

    if let Some(skin) = resolved {
        if let Some(base_img) = load_svg_image(&skin.base_path) {
            win.set_skin_base_image(base_img);
            if let Some(sheen_img) = skin.sheen_path.as_deref().and_then(load_svg_image) {
                win.set_skin_sheen_image(sheen_img);
                win.set_skin_has_sheen(true);
            } else {
                win.set_skin_has_sheen(false);
            }
            if let Some(lid_img) = skin.lid_path.as_deref().and_then(load_svg_image) {
                win.set_skin_lid_image(lid_img);
                win.set_skin_has_lid(true);
            } else {
                win.set_skin_has_lid(false);
            }
            let d = skin.manifest.disc.diameter;
            win.set_skin_disc_size(d);
            win.set_skin_disc_x(skin.manifest.disc.center_x - d / 2.0);
            win.set_skin_disc_y(skin.manifest.disc.center_y - d / 2.0);
            win.set_skin_selected_label(SharedString::from(skin.name()));
            win.set_jewel_case_active(false);
            win.set_skin_active(true);
            return;
        }
    }

    win.set_jewel_case_active(false);
    win.set_skin_active(false);
    win.set_skin_has_sheen(false);
    win.set_skin_has_lid(false);
    win.set_skin_selected_label(SharedString::from("Full disc"));
}

fn open_folder_in_file_manager(path: &Path) {
    let _ = std::fs::create_dir_all(path);
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("explorer").arg(path).spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(path).spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = std::process::Command::new("xdg-open").arg(path).spawn();
    }
}

const LICENSE_HEADER: &str = "MusicSpinNano\nCopyright (C) 2026 Gabriel-Eugen Vaduva\n\nThis program is free software: you can redistribute it and/or modify it under the terms of the GNU General Public License as published by the Free Software Foundation, either version 3 of the License, or (at your option) any later version.\n\n";
const EMBEDDED_LICENSE: &str = include_str!("../../../LICENSE");
const EMBEDDED_NOTICES_MD: &str = include_str!("../../../THIRD-PARTY-NOTICES.md");

fn strip_markdown_inline(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '[' {
            if let Some(close_bracket) = chars[i + 1..].iter().position(|&c| c == ']') {
                let end_b = i + 1 + close_bracket;
                if end_b + 1 < chars.len() && chars[end_b + 1] == '(' {
                    if let Some(close_paren) = chars[end_b + 2..].iter().position(|&c| c == ')') {
                        for &ch in &chars[i + 1..end_b] {
                            if ch != '`' {
                                out.push(ch);
                            }
                        }
                        i = end_b + 2 + close_paren + 1;
                        continue;
                    }
                }
            }
        }
        if chars[i] != '`' {
            out.push(chars[i]);
        }
        i += 1;
    }
    out.trim().to_string()
}

fn parse_third_party_notices(md: &str) -> (String, Vec<(String, String)>) {
    let mut intro = String::new();
    let mut rows = Vec::new();
    let mut in_table = false;
    let mut skipped_header = false;

    for raw_line in md.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            if in_table && !rows.is_empty() {
                break;
            }
            continue;
        }
        if line.starts_with('|') {
            in_table = true;
            let cells: Vec<&str> = line
                .trim_matches('|')
                .split('|')
                .map(str::trim)
                .collect();
            if cells.len() >= 2 {
                let is_separator = cells.iter().all(|c| !c.is_empty() && c.chars().all(|ch| ch == '-' || ch == ':' || ch == ' '));
                if is_separator {
                    continue;
                }
                if !skipped_header {
                    skipped_header = true;
                    continue;
                }
                let name = strip_markdown_inline(cells[0]);
                let license = strip_markdown_inline(cells[1]);
                if !name.is_empty() && !license.is_empty() {
                    rows.push((name, license));
                }
            }
            continue;
        }
        if !in_table && intro.is_empty() {
            intro = strip_markdown_inline(line);
        }
    }

    (intro, rows)
}

fn is_safe_external_url(url: &str) -> bool {
    url.starts_with("https://")
        && url.len() > "https://".len()
        && !url.chars().any(|c| c.is_whitespace() || c.is_control() || matches!(c, '"' | '\'' | '<' | '>' | '&' | '|' | ';' | '`'))
}

fn open_external_url(url: &str) {
    if !is_safe_external_url(url) {
        return;
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", "", url])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(url).spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
}

fn show_about_page(win: &MainWindow, page: i32) {
    win.set_about_version_text(format!("Version {}", env!("CARGO_PKG_VERSION")).into());
    if page == 1 && win.get_about_license_text().is_empty() {
        let text = format!("{LICENSE_HEADER}{}", EMBEDDED_LICENSE.replace("\r\n", "\n"));
        win.set_about_license_text(text.into());
    } else if page == 2 && win.get_about_notices().row_count() == 0 {
        let (intro, rows) = parse_third_party_notices(EMBEDDED_NOTICES_MD);
        win.set_about_notices_intro(intro.into());
        let items: Vec<NoticeItem> = rows
            .into_iter()
            .map(|(name, license)| NoticeItem {
                name: name.into(),
                license: license.into(),
            })
            .collect();
        win.set_about_notices(ModelRc::new(VecModel::from(items)));
    }
    win.set_about_page(page.clamp(0, 2));
    win.set_about_open(true);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_track(
        id: &str,
        title: &str,
        artist: &str,
        album: &str,
        year: Option<i32>,
        genre: Option<&str>,
        duration_seconds: f64,
        is_lossless: bool,
        is_hi_res: bool,
    ) -> TrackRecord {
        TrackRecord {
            id: id.to_string(),
            path: format!("/music/{id}.flac"),
            path_key: format!("/music/{id}.flac"),
            folder_id: "f1".to_string(),
            title: title.to_string(),
            artist: artist.to_string(),
            album_artist: artist.to_string(),
            album: album.to_string(),
            album_id: format!("alb-{album}"),
            track_number: Some(1),
            disc_number: Some(1),
            year,
            genre: genre.map(str::to_string),
            duration_seconds,
            format: if is_lossless { "FLAC" } else { "MP3" }.to_string(),
            sample_rate: if is_hi_res { 96_000 } else { 44_100 },
            bits_per_sample: if is_hi_res { Some(24) } else { Some(16) },
            bitrate_kbps: None,
            channels: 2,
            is_lossless,
            is_hi_res,
            has_embedded_cover: false,
            replaygain_track_gain: None,
            replaygain_track_peak: None,
            replaygain_album_gain: None,
            replaygain_album_peak: None,
            size_bytes: 1000,
            modified_utc: 0,
        }
    }

    fn sample_album(
        id: &str,
        title: &str,
        artist: &str,
        year: Option<i32>,
        genre: Option<&str>,
        duration_seconds: f64,
        is_hi_res: bool,
    ) -> AlbumSummary {
        AlbumSummary {
            album_id: id.to_string(),
            title: title.to_string(),
            album_artist: artist.to_string(),
            year,
            genre: genre.map(str::to_string),
            track_count: 8,
            duration_seconds,
            is_hi_res,
            representative_path: format!("/music/{id}/01.flac"),
        }
    }

    #[test]
    fn marquee_offset_rests_pans_forward_rests_and_returns() {
        // Edge cases: no overflow, non-positive speed, or non-positive elapsed
        assert_eq!(marquee_offset(5.0, 0.0, 36.0, 1.2), 0.0);
        assert_eq!(marquee_offset(5.0, 0.4, 36.0, 1.2), 0.0);
        assert_eq!(marquee_offset(5.0, 100.0, 0.0, 1.2), 0.0);
        assert_eq!(marquee_offset(-1.0, 100.0, 36.0, 1.2), 0.0);

        // overflow = 100px, speed = 50px/s => travel = 2.0s, rest = 1.0s => half = 3.0s, cycle = 6.0s
        let overflow = 100.0_f32;
        let speed = 50.0_f32;
        let rest = 1.0_f64;

        // Start rest [0.0, 1.0)
        assert_eq!(marquee_offset(0.0, overflow, speed, rest), 0.0);
        assert_eq!(marquee_offset(0.99, overflow, speed, rest), 0.0);

        // Forward pan midpoint (t = 2.0 -> 50px)
        assert!((marquee_offset(2.0, overflow, speed, rest) - 50.0).abs() < 0.01);

        // End rest [3.0, 4.0)
        assert!((marquee_offset(3.0, overflow, speed, rest) - 100.0).abs() < 0.01);
        assert!((marquee_offset(3.99, overflow, speed, rest) - 100.0).abs() < 0.01);

        // Reverse pan midpoint (t = 5.0 -> 50px)
        assert!((marquee_offset(5.0, overflow, speed, rest) - 50.0).abs() < 0.01);

        // Wraps cleanly on next cycle (t = 6.5 -> start rest 0px; t = 8.0 -> forward midpoint 50px)
        assert_eq!(marquee_offset(6.5, overflow, speed, rest), 0.0);
        assert!((marquee_offset(8.0, overflow, speed, rest) - 50.0).abs() < 0.01);
    }

    #[test]
    fn track_filter_sort_and_group_cover_all_modes() {
        let tracks = vec![
            sample_track("t1", "Zebra", "Miles Davis", "Kind of Blue", Some(1959), Some("Jazz"), 320.0, true, true),
            sample_track("t2", "Alpha", "Daft Punk", "Discovery", Some(2001), Some("electronic"), 210.0, true, false),
            sample_track("t3", "Beta", "Daft Punk", "Homework", Some(1997), Some("Electronic"), 410.0, false, false),
            sample_track("t4", "Gamma", "Air", "Moon Safari", None, None, 180.0, false, false),
        ];
        let favs: HashSet<String> = ["t2".to_string(), "t4".to_string()].into_iter().collect();

        // Filter modes: Hi-Res (1), Lossless (2), Favorites (3)
        let hires = prepare_tracks(&tracks, "", ListOptions { filter_mode: 1, ..Default::default() }, &favs);
        assert_eq!(hires.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), vec!["t1"]);

        let lossless = prepare_tracks(&tracks, "", ListOptions { filter_mode: 2, ..Default::default() }, &favs);
        assert_eq!(lossless.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), vec!["t2", "t1"]);

        let only_favs = prepare_tracks(&tracks, "", ListOptions { filter_mode: 3, ..Default::default() }, &favs);
        assert_eq!(only_favs.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), vec!["t2", "t4"]);

        // Combined search + filter
        let fav_daft = prepare_tracks(&tracks, "daft", ListOptions { filter_mode: 3, ..Default::default() }, &favs);
        assert_eq!(fav_daft.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), vec!["t2"]);

        // Sort by Year Asc & Desc: missing year always stays last
        let year_asc = prepare_tracks(&tracks, "", ListOptions { sort_by: 3, sort_desc: false, ..Default::default() }, &favs);
        assert_eq!(year_asc.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), vec!["t1", "t3", "t2", "t4"]);

        let year_desc = prepare_tracks(&tracks, "", ListOptions { sort_by: 3, sort_desc: true, ..Default::default() }, &favs);
        assert_eq!(year_desc.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), vec!["t2", "t3", "t1", "t4"]);

        // Sort by Duration Desc
        let dur_desc = prepare_tracks(&tracks, "", ListOptions { sort_by: 4, sort_desc: true, ..Default::default() }, &favs);
        assert_eq!(dur_desc.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), vec!["t3", "t1", "t2", "t4"]);

        // Group by Genre: case-insensitive merge ("electronic" + "Electronic") and "UNKNOWN GENRE" last
        let by_genre = prepare_tracks(&tracks, "", ListOptions { group_by: 4, ..Default::default() }, &favs);
        let grouped = group_tracks(by_genre, 4);
        let headers: Vec<&str> = grouped
            .iter()
            .filter_map(|r| match r {
                GroupedRow::Header(h) => Some(h.as_str()),
                GroupedRow::Item(_) => None,
            })
            .collect();
        assert_eq!(headers, vec!["ELECTRONIC", "JAZZ", "UNKNOWN GENRE"]);

        // Group by Year: numeric order with "NO YEAR" last
        let by_year = prepare_tracks(&tracks, "", ListOptions { group_by: 3, ..Default::default() }, &favs);
        let year_headers: Vec<String> = group_tracks(by_year, 3)
            .into_iter()
            .filter_map(|r| match r {
                GroupedRow::Header(h) => Some(h),
                GroupedRow::Item(_) => None,
            })
            .collect();
        assert_eq!(year_headers, vec!["1959", "1997", "2001", "NO YEAR"]);
    }

    #[test]
    fn album_and_playlist_filter_sort_and_group_cover_all_modes() {
        let albums = vec![
            sample_album("a1", "Kind of Blue", "Miles Davis", Some(1959), Some("Jazz"), 2700.0, true),
            sample_album("a2", "Discovery", "Daft Punk", Some(2001), Some("Electronic"), 3600.0, false),
            sample_album("a3", "1984", "Van Halen", Some(1984), Some("Rock"), 2000.0, false),
            sample_album("a4", "Untitled", "Air", None, None, 1500.0, false),
        ];
        let lossless: HashSet<String> = ["a1".to_string(), "a2".to_string()].into_iter().collect();
        let favs: HashSet<String> = ["a3".to_string()].into_iter().collect();

        // Filter: Lossless & Favorites
        let al_lossless = prepare_albums(&albums, "", ListOptions { filter_mode: 2, ..Default::default() }, &lossless, &favs);
        assert_eq!(al_lossless.iter().map(|a| a.album_id.as_str()).collect::<Vec<_>>(), vec!["a2", "a1"]);

        let al_fav = prepare_albums(&albums, "", ListOptions { filter_mode: 3, ..Default::default() }, &lossless, &favs);
        assert_eq!(al_fav.iter().map(|a| a.album_id.as_str()).collect::<Vec<_>>(), vec!["a3"]);

        // Group albums by Album (A-Z with '#' sentinel last)
        let by_letter = prepare_albums(&albums, "", ListOptions { group_by: 2, ..Default::default() }, &lossless, &favs);
        let letter_headers: Vec<String> = group_albums(by_letter, 2)
            .into_iter()
            .filter_map(|r| match r {
                GroupedRow::Header(h) => Some(h),
                GroupedRow::Item(_) => None,
            })
            .collect();
        assert_eq!(letter_headers, vec!["D", "K", "U", "#"]);

        // Group albums by Artist
        let by_artist = prepare_albums(&albums, "", ListOptions { group_by: 1, ..Default::default() }, &lossless, &favs);
        let artist_headers: Vec<String> = group_albums(by_artist, 1)
            .into_iter()
            .filter_map(|r| match r {
                GroupedRow::Header(h) => Some(h),
                GroupedRow::Item(_) => None,
            })
            .collect();
        assert_eq!(artist_headers, vec!["AIR", "DAFT PUNK", "MILES DAVIS", "VAN HALEN"]);

        // Playlists sort by Duration desc + search
        let playlists = vec![
            PlaylistSummary { id: "p1".into(), name: "Chill Mix".into(), track_count: 5, duration_seconds: 900.0 },
            PlaylistSummary { id: "p2".into(), name: "Workout Mix".into(), track_count: 12, duration_seconds: 2400.0 },
            PlaylistSummary { id: "p3".into(), name: "Jazz Late Night".into(), track_count: 8, duration_seconds: 1800.0 },
        ];
        let pl_sorted = prepare_playlists(&playlists, "mix", ListOptions { sort_by: 4, sort_desc: true, ..Default::default() });
        assert_eq!(pl_sorted.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(), vec!["p2", "p1"]);
    }

    #[test]
    fn visible_window_range_handles_empty_small_and_large_lists() {
        // Empty list
        assert_eq!(visible_window_range(0, 0.0, 246.0, 40.0, 3), (0, 0));
        // Small list fits entirely in viewport
        assert_eq!(visible_window_range(4, 0.0, 246.0, 40.0, 3), (0, 4));
        // Large list (2000 songs) at top renders only ~11 rows instead of all 2000
        let (s0, e0) = visible_window_range(2000, 0.0, 246.0, 40.0, 3);
        assert_eq!(s0, 0);
        assert!(e0 <= 12 && e0 >= 8);
        // Scrolled to row 500 (y = 20_000px): includes overscan before & after
        let (sm, em) = visible_window_range(2000, 20_000.0, 246.0, 40.0, 3);
        assert_eq!(sm, 497);
        assert_eq!(em, 511);
        // Overscrolled past bottom clamps cleanly to the last window
        let (sb, eb) = visible_window_range(2000, 999_999.0, 246.0, 40.0, 3);
        assert_eq!(eb, 2000);
        assert!(sb >= 1985 && sb < 2000);
        // Negative scroll clamps cleanly to top
        assert_eq!(visible_window_range(2000, -50.0, 246.0, 40.0, 3), (s0, e0));
    }

    #[test]
    fn advance_disc_angle_is_frame_rate_independent_and_wraps() {
        // Direct RPM (no scaling coefficient): 33.333 RPM = 200 deg/sec
        // 1 second at 60 FPS vs 1 second at 20 FPS must yield the exact same angle!
        let mut deg_60 = 0.0_f32;
        for _ in 0..60 {
            deg_60 = advance_disc_angle(deg_60, 33.333, 1.0 / 60.0);
        }
        let mut deg_20 = 0.0_f32;
        for _ in 0..20 {
            deg_20 = advance_disc_angle(deg_20, 33.333, 1.0 / 20.0);
        }
        assert!((deg_60 - deg_20).abs() < 0.05, "60fps={deg_60} vs 20fps={deg_20}");
        assert!((deg_60 - 199.998).abs() < 0.05);

        // Exact 1 RPM = 6 deg/sec; 500 RPM = 3000 deg/sec (50 deg per 1/60s frame)
        assert!((advance_disc_angle(0.0, 1.0, 1.0) - 6.0).abs() < 0.01);
        assert!((advance_disc_angle(0.0, 500.0, 1.0 / 60.0) - 50.0).abs() < 0.01);

        // Wraparound past 360 deg
        let wrapped = advance_disc_angle(350.0, 30.0, 0.1); // 180 deg/s * 0.1s = 18 deg -> 8 deg
        assert!((wrapped - 8.0).abs() < 0.01);

        // Non-positive or non-finite dt/rpm leaves angle unchanged
        assert_eq!(advance_disc_angle(42.0, 33.333, 0.0), 42.0);
        assert_eq!(advance_disc_angle(42.0, 0.0, 0.016), 42.0);
        assert_eq!(advance_disc_angle(42.0, f64::NAN, 0.016), 42.0);

        // Rotation must never run when minimized/hidden, spin off, Jewel case enabled, or paused
        assert!(should_spin_disc(true, true, false, true));
        assert!(!should_spin_disc(false, true, false, true)); // minimized / hidden
        assert!(!should_spin_disc(true, false, false, true)); // spin off
        assert!(!should_spin_disc(true, true, true, true));   // jewel case enabled
        assert!(!should_spin_disc(true, true, false, false)); // paused

        // 60 FPS timer stops completely when minimized, spin off, jewel case active, or after coast-down reaches 0
        assert!(should_run_animation_timer(true, true, false, true, 0.0, false));
        assert!(should_run_animation_timer(true, true, false, false, 18.0, false)); // still coasting down
        assert!(!should_run_animation_timer(true, true, false, false, 0.0, false)); // stopped at standstill
        assert!(!should_run_animation_timer(false, true, false, true, 100.0, true)); // minimized stops everything
        assert!(!should_run_animation_timer(true, false, false, true, 100.0, false)); // spin off stops timer
        assert!(!should_run_animation_timer(true, true, true, true, 100.0, false));   // jewel case stops timer
        assert!(should_run_animation_timer(true, false, true, false, 0.0, true));    // visible marquee still animates

        // Spindle spin-up and coast-down inertia are frame-rate independent and converge cleanly
        let mut rpm_60 = 0.0;
        for _ in 0..30 {
            rpm_60 = step_spindle_rpm(rpm_60, 120.0, 1.0 / 60.0);
        }
        let mut rpm_20 = 0.0;
        for _ in 0..10 {
            rpm_20 = step_spindle_rpm(rpm_20, 120.0, 1.0 / 20.0);
        }
        assert!((rpm_60 - rpm_20).abs() < 0.05, "spin-up 60fps={rpm_60} vs 20fps={rpm_20}");
        assert!(rpm_60 > 90.0 && rpm_60 < 120.0);

        // Rapid Play/Pause/Stop mashing: velocity reverses smoothly without snapping or overshooting
        let mut rpm = 0.0;
        for _ in 0..8 {
            rpm = step_spindle_rpm(rpm, 300.0, 1.0 / 60.0);
        }
        let mid_up = rpm;
        assert!(mid_up > 50.0 && mid_up < 250.0);
        // Immediate Pause mid-spin-up coasts down smoothly from `mid_up` (never snaps to 300 or 0)
        for _ in 0..6 {
            let next = step_spindle_rpm(rpm, 0.0, 1.0 / 60.0);
            assert!(next < rpm && next >= 0.0);
            rpm = next;
        }
        let mid_down = rpm;
        assert!(mid_down > 0.0 && mid_down < mid_up);
        // Immediate Play mid-coast-down accelerates smoothly right back up from `mid_down`
        let resumed = step_spindle_rpm(rpm, 300.0, 1.0 / 60.0);
        assert!(resumed > mid_down && resumed < 300.0);

        // Full coast-down from 500 RPM reaches exact 0.0 within ~2 seconds
        let mut coast = 500.0;
        for _ in 0..120 {
            coast = step_spindle_rpm(coast, 0.0, 1.0 / 60.0);
        }
        assert_eq!(coast, 0.0, "coast-down from 500 RPM must settle cleanly to 0.0");

        // Minimum speed (1 RPM) also coasts cleanly to 0.0
        let mut slow = 1.0;
        for _ in 0..30 {
            slow = step_spindle_rpm(slow, 0.0, 1.0 / 60.0);
        }
        assert_eq!(slow, 0.0);
    }

    #[test]
    fn format_scan_summaries_handles_empty_and_full_reports() {
        let empty = ScanReport {
            folders_scanned: 1,
            tracks_added: 0,
            tracks_updated: 0,
            tracks_removed: 0,
            issues_recorded: 0,
        };
        assert_eq!(format_scan_summary(&empty), "Library up to date (1 folder)");

        let full = ScanReport {
            folders_scanned: 2,
            tracks_added: 12,
            tracks_updated: 3,
            tracks_removed: 1,
            issues_recorded: 2,
        };
        assert_eq!(
            format_scan_summary(&full),
            "Library scan complete: +12 added, ~3 updated, -1 removed, 2 skipped"
        );
    }

    #[test]
    fn bundled_ibm_plex_sans_fonts_and_svg_icons_are_present_and_well_formed() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let fonts_dir = root.join("assets/fonts");
        for file in [
            "IBMPlexSans-Regular.ttf",
            "IBMPlexSans-Medium.ttf",
            "IBMPlexSans-SemiBold.ttf",
            "IBMPlexSans-Bold.ttf",
            "LICENSE.txt",
        ] {
            let p = fonts_dir.join(file);
            assert!(p.exists(), "missing bundled font asset: {}", p.display());
            assert!(std::fs::metadata(&p).unwrap().len() > 1000);
        }

        let icons_dir = root.join("assets/icons");
        let expected_icons = [
            "album.svg",
            "all-songs.svg",
            "appearance.svg",
            "chevron-down.svg",
            "chevron-left.svg",
            "close.svg",
            "equalizer.svg",
            "export.svg",
            "filter.svg",
            "folder.svg",
            "hamburger.svg",
            "heart-filled.svg",
            "heart.svg",
            "info.svg",
            "min.svg",
            "next.svg",
            "pause.svg",
            "play.svg",
            "playlist.svg",
            "plus.svg",
            "prev.svg",
            "queue-list.svg",
            "queue.svg",
            "radio.svg",
            "repeat-one.svg",
            "repeat.svg",
            "save-playlist.svg",
            "search.svg",
            "settings.svg",
            "shuffle.svg",
            "trash.svg",
            "volume-low.svg",
            "volume-muted.svg",
            "volume.svg",
        ];
        for icon in expected_icons {
            let p = icons_dir.join(icon);
            let body = std::fs::read_to_string(&p)
                .unwrap_or_else(|e| panic!("failed reading icon {}: {e}", p.display()));
            assert!(body.contains("<svg"), "{icon} missing <svg");
            assert!(
                body.contains("viewBox=\"0 0 24 24\""),
                "{icon} missing 24x24 viewBox"
            );
            assert!(body.contains("</svg>"), "{icon} missing </svg>");
        }
        let app_icon = root.join("assets").join("app-icon.png");
        let icon_bytes = std::fs::read(&app_icon)
            .unwrap_or_else(|e| panic!("failed reading tray icon {}: {e}", app_icon.display()));
        assert!(icon_bytes.starts_with(b"\x89PNG\r\n\x1a\n"), "app-icon.png must be a valid PNG");
    }

    #[test]
    fn parse_app_args_handles_tray_no_tray_and_data_dir() {
        let parsed = parse_app_args(["musicspin-nano", "--tray", "--data-dir", "C:\\MusicData"]);
        assert!(parsed.tray_only);
        assert!(!parsed.no_tray);
        assert_eq!(parsed.data_dir, Some(PathBuf::from("C:\\MusicData")));

        let parsed2 = parse_app_args(["musicspin-nano", "--no-tray", "--data-dir=/tmp/nano"]);
        assert!(!parsed2.tray_only);
        assert!(parsed2.no_tray);
        assert_eq!(parsed2.data_dir, Some(PathBuf::from("/tmp/nano")));

        let empty = parse_app_args(["musicspin-nano"]);
        assert_eq!(empty, AppLaunchArgs::default());
    }

    #[test]
    fn about_documents_parse_license_notices_and_validate_urls() {
        assert!(EMBEDDED_LICENSE.contains("GNU GENERAL PUBLIC LICENSE"));
        assert!(EMBEDDED_LICENSE.contains("Version 3, 29 June 2007"));

        let (intro, rows) = parse_third_party_notices(EMBEDDED_NOTICES_MD);
        assert!(intro.contains("GNU GPL, version 3 or later"));
        assert!(rows.len() >= 10, "expected full component table, got {}", rows.len());
        assert!(rows.iter().any(|(n, l)| n.contains("Slint") && l.contains("GPL-3.0-only")));
        assert!(rows.iter().any(|(n, l)| n.contains("Symphonia") && l.contains("MPL-2.0")));
        assert!(rows.iter().any(|(n, l)| n.contains("IBM Plex Sans") && l.contains("SIL Open Font License 1.1")));
        // Markdown links and backticks must be stripped for clean UI display
        for (n, l) in &rows {
            assert!(!n.contains("](") && !n.contains('`'), "unstripped markdown in name: {n}");
            assert!(!l.contains("](") && !l.contains('`'), "unstripped markdown in license: {l}");
        }

        assert!(is_safe_external_url("https://github.com/vgabi94/MusicSpinNano"));
        assert!(is_safe_external_url(
            "https://github.com/vgabi94/MusicSpinNano/blob/main/THIRD-PARTY-NOTICES.md"
        ));
        assert!(!is_safe_external_url("http://example.com"));
        assert!(!is_safe_external_url("file:///C:/Windows/System32/calc.exe"));
        assert!(!is_safe_external_url("javascript:alert(1)"));
        assert!(!is_safe_external_url("https://example.com/?a=1&b=2"));
        assert!(!is_safe_external_url("https://example.com/foo bar"));
    }

    #[test]
    fn bundled_svg_cd_skins_validate_cleanly() {
        let skins_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../skins");
        let skins = musicspin_core::skins::discover_skins_in_dir(&skins_root);
        assert_eq!(skins.len(), 5, "expected 5 bundled SVG CD skins");
        assert!(
            find_skin_by_id(&skins, "cd-matte-wall-mount").is_none(),
            "cd-matte-wall-mount skin should be removed"
        );
        for expected_id in [
            "cd-graphite-square",
            "cd-cnc-aluminium",
            "cd-rounded-clamshell",
            "cd-frosted-ice",
            "cd-titanium-brass",
        ] {
            let skin = find_skin_by_id(&skins, expected_id)
                .unwrap_or_else(|| panic!("missing bundled skin {expected_id}"));
            assert!(skin.base_path.is_file());
            assert!(
                load_svg_image(&skin.base_path).is_some(),
                "failed to parse base.svg for {expected_id}"
            );
            let sheen = skin.sheen_path.as_deref().expect("missing sheen.svg");
            assert!(
                load_svg_image(sheen).is_some(),
                "failed to parse sheen.svg for {expected_id}"
            );
            let lid = skin.lid_path.as_deref().expect("missing lid.svg");
            assert!(
                load_svg_image(lid).is_some(),
                "failed to parse lid.svg for {expected_id}"
            );
            assert!((110.0..=140.0).contains(&skin.manifest.disc.diameter));
        }
    }

    #[test]
    fn skin_search_dirs_discovers_and_prioritizes_user_skins_over_bundled() {
        const MINIMAL_SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 264 170"><rect width="264" height="170"/></svg>"#;

        let write_skin = |root: &Path, id: &str, name: &str, diameter: f32| {
            let dir = root.join(id);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("skin.json"),
                format!(
                    r#"{{
                        "schema_version": 1,
                        "id": "{id}",
                        "name": "{name}",
                        "disc": {{ "center_x": 132, "center_y": 85, "diameter": {diameter} }},
                        "layers": {{ "base": "base.svg" }}
                    }}"#
                ),
            )
            .unwrap();
            std::fs::write(dir.join("base.svg"), MINIMAL_SVG).unwrap();
        };

        let tmp = tempfile::tempdir().unwrap();
        let exe_dir = tmp.path().join("app");
        let bundled_dir = exe_dir.join("skins");
        let user_dir = exe_dir.join(".usrdata").join("skins");

        write_skin(&bundled_dir, "stock-only", "Stock Only Deck", 120.0);
        write_skin(&bundled_dir, "shared-deck", "Stock Shared Deck", 120.0);
        write_skin(&user_dir, "user-only", "User Custom Deck", 126.0);
        write_skin(&user_dir, "shared-deck", "User Override Deck", 132.0);

        let data_dir = DataDirectory::resolve_with_inputs(None, None, Some(&exe_dir));
        let dirs = skin_search_dirs(&data_dir);

        let bundled_pos = dirs
            .iter()
            .position(|d| d == &bundled_dir)
            .expect("bundled_skins_dir missing");
        let user_pos = dirs
            .iter()
            .position(|d| d == &user_dir)
            .expect("user_skins_dir missing");
        assert!(
            bundled_pos < user_pos,
            "user_skins_dir must have higher precedence than bundled_skins_dir"
        );

        let skins = discover_skins_from_dirs(&dirs);
        let stock_only = find_skin_by_id(&skins, "stock-only").expect("missing bundled skin");
        assert_eq!(stock_only.name(), "Stock Only Deck");

        let user_only = find_skin_by_id(&skins, "user-only").expect("missing user skin");
        assert_eq!(user_only.name(), "User Custom Deck");

        let overridden = find_skin_by_id(&skins, "shared-deck").expect("missing overridden skin");
        assert_eq!(overridden.name(), "User Override Deck");
        assert_eq!(overridden.manifest.disc.diameter, 132.0);

        // With explicit --data-dir, bundled skins next to exe are still discovered while
        // custom skins from <data_dir>/skins take highest precedence
        let custom_data = tmp.path().join("custom-data");
        let custom_user_dir = custom_data.join("skins");
        write_skin(
            &custom_user_dir,
            "custom-dir-skin",
            "Custom Data Skin",
            124.0,
        );
        write_skin(
            &custom_user_dir,
            "stock-only",
            "Custom Data Override",
            130.0,
        );

        let custom_dd = DataDirectory::resolve_with_inputs(Some(custom_data), None, Some(&exe_dir));
        let custom_dirs = skin_search_dirs(&custom_dd);
        let custom_skins = discover_skins_from_dirs(&custom_dirs);
        assert_eq!(
            find_skin_by_id(&custom_skins, "custom-dir-skin")
                .expect("missing --data-dir skin")
                .name(),
            "Custom Data Skin"
        );
        assert_eq!(
            find_skin_by_id(&custom_skins, "stock-only")
                .expect("missing overridden bundled skin")
                .name(),
            "Custom Data Override"
        );
        assert_eq!(
            find_skin_by_id(&custom_skins, "shared-deck")
                .expect("bundled skin should still load under --data-dir")
                .name(),
            "Stock Shared Deck"
        );

        // Deduplication when --data-dir equals <exe_dir> (user_skins_dir == bundled_skins_dir)
        let same_dd =
            DataDirectory::resolve_with_inputs(Some(exe_dir.clone()), None, Some(&exe_dir));
        let same_dirs = skin_search_dirs(&same_dd);
        assert_eq!(
            same_dirs.iter().filter(|d| *d == &bundled_dir).count(),
            1,
            "duplicate skin dir should be deduplicated"
        );
    }

    #[test]
    fn radio_builder_state_workflow_chips_facets_flags_and_errors() {
        let mk = |id: &str, title: &str, artist: &str, genre: &str, year: i32, fmt: &str, hi_res: bool| {
            let path = format!("/music/{id}.{fmt}");
            TrackRecord {
                id: id.into(),
                path_key: path.to_lowercase(),
                path,
                folder_id: "f1".into(),
                title: title.into(),
                artist: artist.into(),
                album_artist: artist.into(),
                album: format!("{artist} Album"),
                album_id: format!("alb-{artist}"),
                track_number: Some(1),
                disc_number: Some(1),
                year: Some(year),
                genre: Some(genre.into()),
                duration_seconds: 210.0,
                format: fmt.into(),
                sample_rate: if hi_res { 96_000 } else { 44_100 },
                bits_per_sample: Some(if hi_res { 24 } else { 16 }),
                bitrate_kbps: Some(900),
                channels: 2,
                is_lossless: fmt == "FLAC",
                is_hi_res: hi_res,
                has_embedded_cover: false,
                replaygain_track_gain: None,
                replaygain_track_peak: None,
                replaygain_album_gain: None,
                replaygain_album_peak: None,
                size_bytes: 1_000_000,
                modified_utc: 0,
            }
        };
        let tracks = vec![
            mk("1", "So What", "Miles Davis", "Jazz", 1959, "FLAC", true),
            mk("2", "Blue in Green", "Miles Davis", "Jazz", 1959, "FLAC", true),
            mk("3", "Enter Sandman", "Metallica", "Metal", 1991, "MP3", false),
            mk("4", "Come As You Are", "Nirvana", "Rock; Grunge", 1991, "FLAC", false),
        ];
        let favs: HashSet<String> = ["1".to_string(), "4".to_string()].into_iter().collect();

        let mut b = RadioBuilderState::default();
        assert!(!b.has_filters());
        assert_eq!(count_radio_matches(&tracks, &b.preview().filter, &favs), 4);

        // Open Genre facet -> lists Jazz, Metal, Rock, Grunge
        b.toggle_facet(1);
        assert_eq!(b.active_facet, Some(RadioTokenKind::Genre));
        b.recompute_suggestions(&tracks);
        assert!(b.suggestions.iter().any(|s| s.value == "Jazz" && s.track_count == 2));

        // Pick Jazz (include) -> creates chip, clears facet, updates live count to 2
        let jazz_idx = b.suggestions.iter().position(|s| s.value == "Jazz").unwrap();
        assert!(b.pick_suggestion(jazz_idx, false));
        assert!(b.active_facet.is_none());
        assert_eq!(b.tokens.len(), 1);
        assert_eq!(b.tokens[0].display_label(), "Jazz");
        assert_eq!(count_radio_matches(&tracks, &b.preview().filter, &favs), 2);

        // Toggle Jazz chip to Exclude -> matches the 2 non-Jazz tracks
        b.toggle_chip(0);
        assert!(b.tokens[0].excluded);
        assert_eq!(b.tokens[0].display_label(), "−Jazz");
        assert_eq!(count_radio_matches(&tracks, &b.preview().filter, &favs), 2);

        // Typing invalid syntax surfaces draft_error and commit_draft rejects without clearing
        b.set_draft("bpm:120".into());
        assert!(b.preview().draft_error.is_some());
        assert!(b.commit_draft().is_err());
        assert_eq!(b.draft, "bpm:120");

        // Typing "-metal" previews 1 matching track (Nirvana) and commits cleanly
        b.set_draft("-genre:Metal".into());
        assert!(b.preview().draft_error.is_none());
        assert_eq!(count_radio_matches(&tracks, &b.preview().filter, &favs), 1);
        assert_eq!(b.commit_draft(), Ok(true));
        assert!(b.draft.is_empty());
        assert_eq!(b.tokens.len(), 2);

        // Empty commit returns Ok(false) (ready to start radio)
        assert_eq!(b.commit_draft(), Ok(false));

        // Force-excluding a suggestion from Format facet
        b.toggle_facet(4);
        b.recompute_suggestions(&tracks);
        let mp3_idx = b.suggestions.iter().position(|s| s.value == "MP3").unwrap();
        assert!(b.pick_suggestion(mp3_idx, true));
        assert!(b.tokens.iter().any(|t| t.kind == RadioTokenKind::Format && t.value == "MP3" && t.excluded));

        // Flags: favorites and prefer_favorites are mutually exclusive
        b.toggle_flag(0); // hi_res on
        b.toggle_flag(1); // favorites on
        assert!(b.hi_res && b.favorites && !b.prefer_favorites);
        b.toggle_flag(2); // prefer_favorites on -> turns favorites off
        assert!(b.hi_res && !b.favorites && b.prefer_favorites);

        // Save/load roundtrip preserves chips & flags
        let saved_filter = b.preview().filter;
        b.clear();
        assert!(!b.has_filters());
        b.load_filter(&saved_filter);
        assert_eq!(b.preview().filter, saved_filter);
        assert!(b.hi_res && b.prefer_favorites && !b.favorites);
        assert_eq!(b.tokens.len(), 3);

        // Remove chip shrinks token list
        b.remove_chip(0);
        assert_eq!(b.tokens.len(), 2);

        // Dismiss suggestions clears active facet & list
        b.toggle_facet(2);
        b.recompute_suggestions(&tracks);
        assert!(!b.suggestions.is_empty());

        // Keyboard Up/Down navigation wraps cleanly and Enter commits highlighted suggestion
        let count = b.suggestions.len();
        assert_eq!(b.selected_suggestion, None);
        b.step_suggestion(1);
        assert_eq!(b.selected_suggestion, Some(0));
        b.step_suggestion(-1);
        assert_eq!(b.selected_suggestion, Some(count - 1));
        b.step_suggestion(1);
        assert_eq!(b.selected_suggestion, Some(0));
        let expected_first = b.suggestions[0].value.clone();
        assert_eq!(b.commit_draft(), Ok(true));
        assert_eq!(b.selected_suggestion, None);
        assert!(b.tokens.iter().any(|t| t.value == expected_first));

        // Typing resets keyboard highlight
        b.set_draft("ja".into());
        b.recompute_suggestions(&tracks);
        b.step_suggestion(1);
        assert_eq!(b.selected_suggestion, Some(0));
        b.set_draft("jaz".into());
        assert_eq!(b.selected_suggestion, None);

        b.dismiss_suggestions();
        b.recompute_suggestions(&tracks);
        assert!(b.suggestions.is_empty());
        assert_eq!(b.selected_suggestion, None);
    }

    #[test]
    fn step_spindle_rpm_handles_spinup_coastdown_reversals_and_invalid_inputs() {
        // Non-finite / zero / negative dt preserves valid current RPM (and clamps invalid current to 0)
        assert_eq!(step_spindle_rpm(45.0, 100.0, 0.0), 45.0);
        assert_eq!(step_spindle_rpm(45.0, 100.0, -0.5), 45.0);
        assert_eq!(step_spindle_rpm(45.0, 100.0, f64::NAN), 45.0);
        assert_eq!(step_spindle_rpm(f64::NAN, 45.0, 0.0), 0.0);
        assert!(step_spindle_rpm(f64::NAN, 45.0, 0.016) > 0.0);
        assert_eq!(step_spindle_rpm(-10.0, 45.0, 0.0), 0.0);
        assert_eq!(step_spindle_rpm(0.0, f64::INFINITY, 0.1), 0.0);

        // Smooth monotonic spin-up from rest to 45 RPM
        let mut rpm = 0.0;
        for _ in 0..40 {
            let next = step_spindle_rpm(rpm, 45.0, 0.016);
            assert!(next >= rpm && next <= 45.0, "non-monotonic spin-up: {rpm} -> {next}");
            rpm = next;
        }
        assert!(rpm > 25.0, "expected meaningful acceleration after 0.64s, got {rpm}");
        // Eventually snaps cleanly to exact target
        for _ in 0..300 {
            rpm = step_spindle_rpm(rpm, 45.0, 0.016);
        }
        assert_eq!(rpm, 45.0);

        // Smooth damped coast-down to exact 0.0 (never negative)
        let mut coast = 120.0;
        for _ in 0..20 {
            let next = step_spindle_rpm(coast, 0.0, 0.016);
            assert!(next <= coast && next >= 0.0, "invalid coast-down: {coast} -> {next}");
            coast = next;
        }
        assert!(coast < 120.0 && coast > 0.0);
        for _ in 0..500 {
            coast = step_spindle_rpm(coast, 0.0, 0.016);
        }
        assert_eq!(coast, 0.0);

        // Rapid Play/Pause/Stop reversals stay smooth and bounded
        let mid = step_spindle_rpm(0.0, 200.0, 0.15);
        assert!(mid > 0.0 && mid < 200.0);
        let paused = step_spindle_rpm(mid, 0.0, 0.10);
        assert!(paused < mid && paused > 0.0);
        let resumed = step_spindle_rpm(paused, 200.0, 0.10);
        assert!(resumed > paused && resumed <= 200.0);

        // Decelerating to a lower non-zero target (e.g. slider dragged from 300 -> 45 RPM)
        let mut lowered = 300.0;
        for _ in 0..300 {
            lowered = step_spindle_rpm(lowered, 45.0, 0.016);
            assert!(lowered >= 45.0 && lowered <= 300.0);
        }
        assert_eq!(lowered, 45.0);
    }

    fn write_tagged_wav(
        path: &Path,
        sample_rate: u32,
        bits_per_sample: u16,
        duration_secs: f32,
        title: &str,
        artist: &str,
        album: &str,
        genre: &str,
        year: &str,
        track_no: &str,
    ) {
        let channels: u16 = 2;
        let bytes_per_sample = (bits_per_sample / 8) as usize;
        let frames = ((sample_rate as f32) * duration_secs).max(1.0) as usize;
        let data_len = frames * (channels as usize) * bytes_per_sample;
        let byte_rate = sample_rate * u32::from(channels) * u32::from(bits_per_sample / 8);
        let block_align = channels * (bits_per_sample / 8);

        let mut info = Vec::new();
        info.extend_from_slice(b"INFO");
        for (tag, val) in [
            (b"INAM", title),
            (b"IART", artist),
            (b"IPRD", album),
            (b"IGNR", genre),
            (b"ICRD", year),
            (b"ITRK", track_no),
        ] {
            if !val.is_empty() {
                let mut bytes = val.as_bytes().to_vec();
                bytes.push(0); // null terminator
                info.extend_from_slice(tag);
                info.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
                info.extend_from_slice(&bytes);
                if bytes.len() % 2 == 1 {
                    info.push(0);
                }
            }
        }

        let riff_payload_size = 4 + (8 + 16) + (8 + data_len) + (8 + info.len());
        let mut buf = Vec::with_capacity(8 + riff_payload_size);
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&(riff_payload_size as u32).to_le_bytes());
        buf.extend_from_slice(b"WAVE");

        buf.extend_from_slice(b"fmt ");
        buf.extend_from_slice(&16u32.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes()); // PCM
        buf.extend_from_slice(&channels.to_le_bytes());
        buf.extend_from_slice(&sample_rate.to_le_bytes());
        buf.extend_from_slice(&byte_rate.to_le_bytes());
        buf.extend_from_slice(&block_align.to_le_bytes());
        buf.extend_from_slice(&bits_per_sample.to_le_bytes());

        buf.extend_from_slice(b"data");
        buf.extend_from_slice(&(data_len as u32).to_le_bytes());
        buf.resize(buf.len() + data_len, 0u8);

        buf.extend_from_slice(b"LIST");
        buf.extend_from_slice(&(info.len() as u32).to_le_bytes());
        buf.extend_from_slice(&info);

        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, buf).unwrap();
    }

    #[test]
    fn move_playlist_track_by_visual_index_preserves_db_positions_with_missing_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let music = tmp.path().join("music");
        let t1 = music.join("01_alpha.wav");
        let t2 = music.join("02_beta.wav");
        let t3 = music.join("03_gamma.wav");
        write_tagged_wav(&t1, 44_100, 16, 0.25, "Alpha", "Artist A", "Alb", "Jazz", "1959", "1");
        write_tagged_wav(&t2, 44_100, 16, 0.25, "Beta", "Artist A", "Alb", "Jazz", "1959", "2");
        write_tagged_wav(&t3, 44_100, 16, 0.25, "Gamma", "Artist A", "Alb", "Jazz", "1959", "3");

        let db = LibraryDb::open_in_memory().unwrap();
        db.add_folder(&music).unwrap();
        db.scan_all_folders().unwrap();
        let tracks = db.list_tracks(10).unwrap();
        assert_eq!(tracks.len(), 3);

        let pl = db.create_playlist("Mix").unwrap();
        for t in &tracks {
            db.add_track_to_playlist(&pl.id, t).unwrap();
        }

        // Remove the middle file from disk and rescan so playlist_entries has a dangling row at pos 1
        std::fs::remove_file(&t2).unwrap();
        db.scan_all_folders().unwrap();

        let entries = db.list_playlist_track_entries(&pl.id).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].0, 0);
        assert_eq!(entries[1].0, 2);
        let first_id = entries[0].1.id.clone();
        let second_id = entries[1].1.id.clone();

        // Moving visual index 1 -> 0 must swap exact DB positions (2 -> 0), not fail or target missing row
        assert!(move_playlist_track_by_visual_index(&db, &pl.id, 1, 0));
        let after = db.list_playlist_track_entries(&pl.id).unwrap();
        assert_eq!(after.len(), 2);
        assert_eq!(after[0].1.id, second_id);
        assert_eq!(after[1].1.id, first_id);

        // Edge cases: out-of-bounds and unknown playlist return false cleanly
        assert!(!move_playlist_track_by_visual_index(&db, &pl.id, 0, 99));
        assert!(!move_playlist_track_by_visual_index(&db, &pl.id, 99, 0));
        assert!(!move_playlist_track_by_visual_index(&db, "nonexistent", 0, 1));
    }

    type SlintTestJob = (Box<dyn FnOnce() + Send>, mpsc::Sender<std::thread::Result<()>>);

    fn run_on_slint_test_thread<F: FnOnce() + Send + 'static>(f: F) {
        static DISPATCH: std::sync::OnceLock<mpsc::Sender<SlintTestJob>> =
            std::sync::OnceLock::new();
        let tx = DISPATCH.get_or_init(|| {
            let (tx, rx) = mpsc::channel::<SlintTestJob>();
            thread::Builder::new()
                .name("slint-headless-tests".into())
                .spawn(move || {
                    i_slint_backend_testing::init_no_event_loop();
                    while let Ok((job, done)) = rx.recv() {
                        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
                        let _ = done.send(res);
                    }
                })
                .expect("spawn slint headless test thread");
            tx
        });
        let (done_tx, done_rx) = mpsc::channel();
        tx.send((Box::new(f), done_tx))
            .expect("send job to slint headless test thread");
        if let Err(payload) = done_rx.recv().expect("receive slint test result") {
            std::panic::resume_unwind(payload);
        }
    }

    struct HeadlessApp {
        _tmp: tempfile::TempDir,
        win: MainWindow,
        _db: Rc<RefCell<LibraryDb>>,
        settings: Rc<RefCell<AppSettings>>,
        ui_state: Rc<RefCell<UiState>>,
        settings_path: PathBuf,
        stations_path: PathBuf,
    }

    impl HeadlessApp {
        fn new_with_library(populate_tracks: bool) -> Self {
            Self::new_with_provider(
                populate_tracks,
                Arc::new(musicspin_core::audio::output::NullAudioProvider),
            )
        }

        fn new_with_provider(
            populate_tracks: bool,
            provider: Arc<dyn AudioOutputProvider>,
        ) -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let data_dir = DataDirectory::resolve(Some(tmp.path().join("data")));
            data_dir.ensure_exists().unwrap();
            let settings_path = data_dir.settings_file();
            let stations_path = data_dir.stations_file();

            let db = Rc::new(RefCell::new(LibraryDb::open(&data_dir.library_db()).unwrap()));
            if populate_tracks {
                let music = tmp.path().join("music");
                write_tagged_wav(
                    &music.join("Miles Davis/Kind of Blue/01 So What.wav"),
                    96_000,
                    24,
                    0.5,
                    "So What",
                    "Miles Davis",
                    "Kind of Blue",
                    "Jazz; Modal",
                    "1959",
                    "1",
                );
                write_tagged_wav(
                    &music.join("Miles Davis/Kind of Blue/02 Blue in Green.wav"),
                    96_000,
                    24,
                    0.5,
                    "Blue in Green",
                    "Miles Davis",
                    "Kind of Blue",
                    "Jazz",
                    "1959",
                    "2",
                );
                write_tagged_wav(
                    &music.join("Metallica/Black Album/01 Enter Sandman.wav"),
                    44_100,
                    16,
                    0.5,
                    "Enter Sandman",
                    "Metallica",
                    "Black Album",
                    "Metal",
                    "1991",
                    "1",
                );
                write_tagged_wav(
                    &music.join("Nirvana/Nevermind/01 Smells Like Teen Spirit.wav"),
                    44_100,
                    16,
                    0.5,
                    "Smells Like Teen Spirit",
                    "Nirvana",
                    "Nevermind",
                    "Grunge, Rock",
                    "1991",
                    "1",
                );
                db.borrow().add_folder(&music).unwrap();
                db.borrow().scan_all_folders().unwrap();
            }

            let settings = Rc::new(RefCell::new(AppSettings::default()));
            let engine = PlaybackEngine::new(Arc::clone(&provider));
            let (thumb_tx, thumb_rx) = mpsc::channel::<ThumbReq>();
            let (_thumb_res_tx, thumb_res_rx) = mpsc::channel::<ThumbRes>();
            drop(thumb_rx);

            let ui_state = Rc::new(RefCell::new(UiState {
                audio_provider: provider,
                engine,
                current_accent: AccentPalette::default(),
                last_track_id: None,
                last_queue_sig: (0, None, false),
                volume_pct: 100.0,
                muted: false,
                volume_in_db: false,
                repeat_mode: RepeatMode::Off,
                eq_settings: EqualizerSettings::default(),
                watch_enabled: false,
                watcher: LibraryWatcher::new(DEFAULT_WATCH_DEBOUNCE),
                bg_scan_rx: None,
                bg_scan_queued: false,
                status_notice_until: None,
                bg_loudness_running: true, // avoid spawning r128 background threads in unit tests
                ipc_rx: None,
                media_controls: None,
                media_rx: None,
                taskbar_toolbar: None,
                taskbar_attach_attempted: true,
                current_cover_path: None,
                fallback_cover_rgba: None,
                current_cover_rgba: None,
                cached_blur_key: None,
                spin_speed_rpm: 45.0,
                tray: None,
                last_tray_tooltip: APP_TRAY_NAME.to_string(),
                last_tray_playing: false,
                library_db_path: data_dir.library_db(),
                queue_path: data_dir.queue_file(),
                stations_path: stations_path.clone(),
                covers_dir: data_dir.covers_dir(),
                output_devices: vec![None],
                default_device_name: "System default".to_string(),
                configured_device: None,
                device_refresh_rx: None,
                thumb_cache: HashMap::new(),
                thumb_pending: HashSet::new(),
                thumb_tx,
                thumb_rx: thumb_res_rx,
                search_query: String::new(),
                list_options: ListOptions::default(),
                view_mode: 0,
                all_tracks: Vec::new(),
                all_albums: Vec::new(),
                all_playlists: Vec::new(),
                lossless_albums: HashSet::new(),
                favorite_ids: HashSet::new(),
                favorite_albums: HashSet::new(),
                favorite_tracks: Vec::new(),
                cached_queue_rows: Vec::new(),
                queue_window: (0, 0),
                queue_scroll_y: 0.0,
                cached_album_rows: Vec::new(),
                albums_window: (0, 0),
                albums_scroll_y: 0.0,
                cached_song_rows: Vec::new(),
                songs_window: (0, 0),
                songs_scroll_y: 0.0,
                cached_fav_rows: Vec::new(),
                favs_window: (0, 0),
                favs_scroll_y: 0.0,
                skins_dir: data_dir.user_skins_dir(),
                available_skins: discover_skins_from_dirs(&[Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../skins")]),
                radio_builder: RadioBuilderState::default(),
                recent_stations_cache: Vec::new(),
                updater: UpdateController::new(&data_dir),
                restart_exe_on_exit: None,
            }));

            let win = MainWindow::new().unwrap();
            apply_settings_to_ui(&win, &settings.borrow());
            apply_volume_to_ui(&win, &ui_state.borrow());
            {
                let st = ui_state.borrow();
                st.updater.sync_to_ui(&win);
                apply_disc_skin_to_ui(&win, &st, settings.borrow().disc_skin.as_deref());
                sync_eq_to_ui(&win, &st.eq_settings, &settings.borrow());
                sync_output_devices_to_ui(&win, &st);
            }
            refresh_library_cache(&win, &db.borrow(), &mut ui_state.borrow_mut());
            load_initial_queue(&win, &db.borrow(), &mut ui_state.borrow_mut());
            wire_window_callbacks(&win, &db, &settings, &ui_state, &data_dir, &settings_path);
            let _ = win.show();
            win.window().dispatch_event(slint::platform::WindowEvent::WindowActiveChanged(true));

            Self {
                _tmp: tmp,
                win,
                _db: db,
                settings,
                ui_state,
                settings_path,
                stations_path,
            }
        }
    }

    impl Drop for HeadlessApp {
        fn drop(&mut self) {
            self.ui_state.borrow_mut().engine.stop();
        }
    }

    #[test]
    fn headless_radio_builder_end_to_end_and_edge_cases() {
        run_on_slint_test_thread(|| {
            let app = HeadlessApp::new_with_library(true);
            let w = &app.win;

        // Switch to Radio tab -> sees all 4 tracks
        w.invoke_select_view_mode(5);
        assert_eq!(w.get_view_mode(), 5);
        assert_eq!(w.get_radio_match_count(), 4);
        assert_eq!(w.get_radio_draft_error().as_str(), "");
        assert!(!w.get_radio_on_air());

        // Type "ja" -> autocomplete suggests Jazz (2 tracks)
        w.set_radio_filter_query("ja".into());
        w.invoke_radio_query_edited("ja".into());
        let sugs = w.get_radio_suggestions();
        assert!(sugs.row_count() >= 1);
        assert_eq!(sugs.row_data(0).unwrap().value.as_str(), "Jazz");
        assert_eq!(sugs.row_data(0).unwrap().count, 2);

        // Keyboard Up/Down wrapping
        assert_eq!(w.get_radio_suggestion_index(), -1);
        w.invoke_step_radio_suggestion(1);
        assert_eq!(w.get_radio_suggestion_index(), 0);
        w.invoke_step_radio_suggestion(-1);
        assert_eq!(w.get_radio_suggestion_index(), (sugs.row_count() as i32) - 1);
        w.invoke_step_radio_suggestion(1);
        assert_eq!(w.get_radio_suggestion_index(), 0);

        // Enter commits highlighted suggestion as chip, clears input, updates match count to 2
        w.invoke_commit_radio_query();
        assert_eq!(w.get_radio_filter_query().as_str(), "");
        assert_eq!(w.get_radio_chips().row_count(), 1);
        assert_eq!(w.get_radio_chips().row_data(0).unwrap().label.as_str(), "Jazz");
        assert!(!w.get_radio_chips().row_data(0).unwrap().excluded);
        assert_eq!(w.get_radio_match_count(), 2);

        // Flip chip to exclude -> matches the 2 non-Jazz tracks (Metallica + Nirvana)
        w.invoke_toggle_radio_chip(0);
        assert!(w.get_radio_chips().row_data(0).unwrap().excluded);
        assert_eq!(w.get_radio_chips().row_data(0).unwrap().label.as_str(), "−Jazz");
        assert_eq!(w.get_radio_match_count(), 2);

        // Invalid syntax sets inline error and prevents starting radio or preparing save
        w.set_radio_filter_query("bpm:120".into());
        w.invoke_radio_query_edited("bpm:120".into());
        assert!(!w.get_radio_draft_error().is_empty());
        w.invoke_start_custom_radio();
        assert!(!w.get_radio_on_air());
        w.invoke_prepare_save_station();
        assert!(!w.get_radio_save_open());

        // Clear invalid draft, add "-genre:Metal" + "90s" -> 1 match (Nirvana)
        w.set_radio_filter_query("-genre:Metal".into());
        w.invoke_radio_query_edited("-genre:Metal".into());
        assert_eq!(w.get_radio_draft_error().as_str(), "");
        assert_eq!(w.get_radio_match_count(), 1);
        w.invoke_commit_radio_query();
        assert_eq!(w.get_radio_chips().row_count(), 2);

        // Edge case: 0-match filter (Hi-Res + excluded Jazz + excluded Metal -> 0 tracks) refuses to start
        w.invoke_toggle_radio_flag(0); // Hi-Res on
        assert!(w.get_radio_hires_only());
        assert_eq!(w.get_radio_match_count(), 0);
        w.invoke_start_custom_radio();
        assert!(!w.get_radio_on_air());
        w.invoke_toggle_radio_flag(0); // Hi-Res off -> back to 1 match
        assert_eq!(w.get_radio_match_count(), 1);

        // Save station prompt pre-fills description, saves to disk, and shows in Saved list
        w.invoke_prepare_save_station();
        assert!(w.get_radio_save_open());
        assert!(!w.get_radio_save_name().is_empty());
        w.invoke_save_custom_station("90s Alt".into());
        assert_eq!(w.get_saved_stations().row_count(), 1);
        assert_eq!(w.get_saved_stations().row_data(0).unwrap().name.as_str(), "90s Alt");
        assert!(StationsFile::load(&app.stations_path).unwrap().saved.len() == 1);

        // Start custom radio -> on air, then end radio -> recorded in Recent stations
        w.invoke_start_custom_radio();
        assert!(w.get_radio_on_air());
        w.invoke_end_radio();
        assert!(!w.get_radio_on_air());
        assert_eq!(w.get_recent_stations().row_count(), 1);

        // Clear all filters, then load saved station back into builder
        w.invoke_clear_radio_filters();
        assert_eq!(w.get_radio_chips().row_count(), 0);
        assert_eq!(w.get_radio_match_count(), 4);
        w.invoke_load_saved_station("90s Alt".into());
        assert_eq!(w.get_radio_chips().row_count(), 2);
        assert_eq!(w.get_radio_match_count(), 1);

        // Out-of-bounds / negative indices safely no-op
        w.invoke_pick_radio_suggestion(-1, false);
        w.invoke_pick_radio_suggestion(99, true);
        w.invoke_toggle_radio_chip(-1);
        w.invoke_toggle_radio_chip(99);
        w.invoke_remove_radio_chip(-1);
        w.invoke_remove_radio_chip(99);
        w.invoke_start_recent_station(-1);
        w.invoke_start_recent_station(99);
        w.invoke_load_recent_station(99);
        assert_eq!(w.get_radio_chips().row_count(), 2);

        // Replay recent station & delete saved station
        w.invoke_start_recent_station(0);
        assert!(w.get_radio_on_air());
        w.invoke_end_radio();
        w.invoke_delete_saved_station("90s Alt".into());
        assert_eq!(w.get_saved_stations().row_count(), 0);
        });
    }

    #[test]
    fn headless_custom_eq_presets_end_to_end_and_edge_cases() {
        run_on_slint_test_thread(|| {
            let app = HeadlessApp::new_with_library(false);
            let w = &app.win;

        // Initial state: Flat, disabled, only built-in presets
        let builtin_count = w.get_eq_presets().row_count();
        assert_eq!(builtin_count, BUILTIN_PRESETS.len());
        assert_eq!(w.get_eq_preset_label().as_str(), "Flat");
        assert!(!w.get_eq_enabled());

        // Adjust band with extreme value -> clamps to +12 dB, enables EQ, shows headroom, label = Custom
        w.invoke_set_eq_band(0, 99.0);
        w.invoke_set_eq_band(9, -99.0);
        assert!(w.get_eq_enabled());
        assert_eq!(w.get_eq_preset_label().as_str(), "Custom");
        assert!(!w.get_eq_headroom_text().is_empty());
        assert_eq!(w.get_eq_bands().row_data(0).unwrap().gain_db, 12.0);
        assert_eq!(w.get_eq_bands().row_data(9).unwrap().gain_db, -12.0);

        // Out-of-bounds band index safely no-ops
        w.invoke_set_eq_band(-1, 5.0);
        w.invoke_set_eq_band(99, 5.0);

        // Attempting to overwrite a built-in preset or empty name fails with status notice
        w.invoke_save_eq_preset("Rock".into());
        assert!(w.get_status_notice_text().as_str().contains("built-in"));
        assert_eq!(w.get_eq_presets().row_count(), builtin_count);
        w.invoke_save_eq_preset("   ".into());
        assert_eq!(w.get_eq_presets().row_count(), builtin_count);

        // Save valid custom preset -> persists to disk, appears in dropdown with is_user=true
        w.set_eq_save_open(true);
        w.invoke_save_eq_preset("Late Night".into());
        assert!(!w.get_eq_save_open());
        assert_eq!(w.get_eq_preset_label().as_str(), "Late Night");
        assert_eq!(w.get_eq_presets().row_count(), builtin_count + 1);
        let user_item = w.get_eq_presets().row_data(builtin_count).unwrap();
        assert_eq!(user_item.id.as_str(), "late-night");
        assert_eq!(user_item.label.as_str(), "Late Night");
        assert!(user_item.is_user);
        assert!(user_item.selected);
        let disk = AppSettings::load(&app.settings_path).unwrap();
        assert!(disk.equalizer_presets.as_ref().unwrap().contains_key("late-night"));

        // Reset to Flat, then re-select custom preset -> restores exact gains
        w.invoke_reset_eq();
        assert_eq!(w.get_eq_preset_label().as_str(), "Flat");
        assert_eq!(w.get_eq_bands().row_data(0).unwrap().gain_db, 0.0);
        w.invoke_select_eq_preset("late-night".into());
        assert_eq!(w.get_eq_preset_label().as_str(), "Late Night");
        assert_eq!(w.get_eq_bands().row_data(0).unwrap().gain_db, 12.0);
        assert_eq!(w.get_eq_bands().row_data(9).unwrap().gain_db, -12.0);

        // Selecting unknown preset or deleting built-in preset is safely rejected
        w.invoke_select_eq_preset("does-not-exist".into());
        assert_eq!(w.get_eq_preset_label().as_str(), "Late Night");
        w.invoke_delete_eq_preset("flat".into());
        assert!(w.get_status_notice_text().as_str().contains("built-in"));
        assert_eq!(w.get_eq_presets().row_count(), builtin_count + 1);

        // Delete active custom preset -> removed from dropdown & disk, label falls back to Custom while gains stay
        w.invoke_delete_eq_preset("late-night".into());
        assert_eq!(w.get_eq_presets().row_count(), builtin_count);
        assert_eq!(w.get_eq_preset_label().as_str(), "Custom");
        assert_eq!(w.get_eq_bands().row_data(0).unwrap().gain_db, 12.0);
        });
    }

    #[test]
    fn headless_playlist_and_album_drilldown_end_to_end_and_edge_cases() {
        run_on_slint_test_thread(|| {
            let app = HeadlessApp::new_with_library(true);
            let w = &app.win;

        // Save queue (4 tracks) as a playlist
        w.invoke_save_queue_as_playlist("My Mix".into());
        w.invoke_select_view_mode(3);
        assert_eq!(w.get_playlists_list().row_count(), 1);
        let pl_id = w.get_playlists_list().row_data(0).unwrap().playlist_id;

        // Open playlist drill-down
        w.invoke_open_playlist(pl_id.clone());
        assert_eq!(w.get_selected_playlist_id().as_str(), pl_id.as_str());
        assert_eq!(w.get_selected_playlist_title().as_str(), "My Mix");
        assert!(w.get_selected_playlist_subtitle().as_str().starts_with("4 tracks"));
        assert_eq!(w.get_playlist_detail_tracks().row_count(), 4);

        // Play specific track inside playlist (index 2) -> active flag updates in detail view
        let third_id = w.get_playlist_detail_tracks().row_data(2).unwrap().track_id;
        w.invoke_play_playlist_track(pl_id.clone(), 2);
        assert!(w.get_playing());
        assert!(w.get_playlist_detail_tracks().row_data(2).unwrap().active);
        assert_eq!(
            app.ui_state.borrow().last_track_id.as_deref(),
            Some(third_id.as_str())
        );

        // Edge case: negative & out-of-bounds play index clamp safely without panic
        w.invoke_play_playlist_track(pl_id.clone(), -5);
        assert!(w.get_playlist_detail_tracks().row_data(0).unwrap().active);
        w.invoke_play_playlist_track(pl_id.clone(), 999);
        assert!(w.get_playlist_detail_tracks().row_data(3).unwrap().active);

        // Toggle favorite while playlist detail is open -> heart updates live in detail list
        let first_id = w.get_playlist_detail_tracks().row_data(0).unwrap().track_id;
        assert!(!w.get_playlist_detail_tracks().row_data(0).unwrap().favorite);
        w.invoke_toggle_favorite(first_id.clone());
        assert!(w.get_playlist_detail_tracks().row_data(0).unwrap().favorite);

        // Reorder track 0 -> 1 inside playlist detail
        let second_id = w.get_playlist_detail_tracks().row_data(1).unwrap().track_id;
        w.invoke_move_playlist_track(pl_id.clone(), 0, 1);
        assert_eq!(w.get_playlist_detail_tracks().row_data(0).unwrap().track_id, second_id);
        assert_eq!(w.get_playlist_detail_tracks().row_data(1).unwrap().track_id, first_id);

        // Out-of-bounds move/remove safely no-op
        w.invoke_move_playlist_track(pl_id.clone(), -1, 0);
        w.invoke_move_playlist_track(pl_id.clone(), 0, 99);
        w.invoke_remove_playlist_track(pl_id.clone(), -1);
        w.invoke_remove_playlist_track(pl_id.clone(), 99);
        assert_eq!(w.get_playlist_detail_tracks().row_count(), 4);

        // Remove track by entry position -> shrinks to 3 tracks and updates subtitle
        let pos0 = w.get_playlist_detail_tracks().row_data(0).unwrap().row_index;
        w.invoke_remove_playlist_track(pl_id.clone(), pos0);
        assert_eq!(w.get_playlist_detail_tracks().row_count(), 3);
        assert!(w.get_selected_playlist_subtitle().as_str().starts_with("3 tracks"));

        // Deleting currently open playlist clears selected_playlist_id
        w.invoke_delete_playlist(pl_id.clone());
        assert_eq!(w.get_selected_playlist_id().as_str(), "");
        assert_eq!(w.get_playlists_list().row_count(), 0);

        // Opening nonexistent playlist clears state safely
        w.invoke_open_playlist("ghost-playlist".into());
        assert_eq!(w.get_selected_playlist_id().as_str(), "");

        // Album drill-down & tab switching resets selected album
        w.invoke_select_view_mode(1);
        assert_eq!(w.get_albums_total_rows(), 3);
        let first_alb_id = w.get_albums_list().row_data(0).unwrap().album_id;
        w.invoke_open_album(first_alb_id.clone());
        assert_eq!(w.get_selected_album_id(), first_alb_id);
        assert!(w.get_album_detail_tracks().row_count() >= 1);
        w.invoke_select_view_mode(0);
        assert_eq!(w.get_selected_album_id().as_str(), "");
        });
    }

    fn dispatch_key(win: &MainWindow, text: impl Into<SharedString>) {
        let t: SharedString = text.into();
        win.window()
            .dispatch_event(slint::platform::WindowEvent::KeyPressed { text: t.clone() });
        win.window()
            .dispatch_event(slint::platform::WindowEvent::KeyReleased { text: t });
    }

    fn dispatch_ctrl_key(win: &MainWindow, text: impl Into<SharedString>) {
        let ctrl: SharedString = slint::platform::Key::Control.into();
        win.window()
            .dispatch_event(slint::platform::WindowEvent::KeyPressed { text: ctrl.clone() });
        dispatch_key(win, text);
        win.window()
            .dispatch_event(slint::platform::WindowEvent::KeyReleased { text: ctrl });
    }

    #[test]
    fn headless_playback_queue_search_settings_and_keyboard_shortcuts() {
        run_on_slint_test_thread(|| {
            let app = HeadlessApp::new_with_library(true);
            let w = &app.win;

        // Initial queue loaded with 4 tracks, stopped
        assert_eq!(w.get_queue_total_rows(), 4);
        assert!(!w.get_playing());

        // Space shortcut toggles play/pause via real Slint key dispatch
        dispatch_key(w, " ");
        assert!(w.get_playing());
        dispatch_key(w, " ");
        assert!(!w.get_playing());

        // Ctrl+Down / Ctrl+Up step volume by 1% via real Slint modifier key dispatch
        assert_eq!(w.get_volume_text().as_str(), "100%");
        dispatch_ctrl_key(w, slint::platform::Key::DownArrow);
        assert_eq!(w.get_volume_text().as_str(), "99%");
        dispatch_ctrl_key(w, slint::platform::Key::UpArrow);
        assert_eq!(w.get_volume_text().as_str(), "100%");

        // Ctrl+, toggles Settings dialog open and closed
        assert!(!w.get_settings_open());
        dispatch_ctrl_key(w, ",");
        assert!(w.get_settings_open());
        dispatch_ctrl_key(w, ",");
        assert!(!w.get_settings_open());

        // Volume typed, mute, and dB unit toggle (including invalid input ignored)
        w.invoke_set_volume_typed("50%".into());
        assert_eq!(w.get_volume_text().as_str(), "50%");
        w.invoke_set_volume_typed("not-a-volume".into());
        assert_eq!(w.get_volume_text().as_str(), "50%");
        w.invoke_toggle_mute();
        assert!(w.get_muted());
        assert_eq!(w.get_volume_icon_state(), 0);
        w.invoke_toggle_mute();
        assert!(!w.get_muted());

        // Repeat cycle 0 -> 1 -> 2 -> 0 & shuffle toggle
        assert_eq!(w.get_repeat_mode(), 0);
        w.invoke_cycle_repeat();
        assert_eq!(w.get_repeat_mode(), 1);
        w.invoke_cycle_repeat();
        assert_eq!(w.get_repeat_mode(), 2);
        w.invoke_cycle_repeat();
        assert_eq!(w.get_repeat_mode(), 0);
        w.invoke_toggle_shuffle();
        assert!(w.get_shuffle());

        // Queue reorder, remove, and clear (plus out-of-bounds safety)
        let q0 = w.get_queue_tracks().row_data(0).unwrap().track_id;
        let q1 = w.get_queue_tracks().row_data(1).unwrap().track_id;
        w.invoke_move_queue_track(0, 1);
        assert_eq!(w.get_queue_tracks().row_data(0).unwrap().track_id, q1);
        assert_eq!(w.get_queue_tracks().row_data(1).unwrap().track_id, q0);
        w.invoke_move_queue_track(-1, 99);
        w.invoke_remove_queue_track(99);
        w.invoke_remove_queue_track(3);
        assert_eq!(w.get_queue_total_rows(), 3);
        w.invoke_clear_queue();
        assert_eq!(w.get_queue_total_rows(), 0);
        assert_eq!(w.get_track_title().as_str(), "No track loaded");

        // Search & Hi-Res filter in All Songs
        w.invoke_select_view_mode(2);
        assert_eq!(w.get_songs_total_rows(), 4);
        w.set_filter_mode(1); // Hi-Res only
        w.invoke_filter_changed();
        assert_eq!(w.get_songs_total_rows(), 2); // Only the 2 Miles Davis 96k/24b tracks
        w.set_search_query("nonexistent-xyz".into());
        w.invoke_search_changed("nonexistent-xyz".into());
        assert_eq!(w.get_songs_total_rows(), 0);

        // Disc skin selection: Jewel case, bundled SVG skin, and invalid skin fallback to Full disc
        w.invoke_select_disc_skin(JEWEL_CASE_SKIN_ID.into());
        assert!(w.get_jewel_case_active());
        assert!(!w.get_skin_active());
        w.invoke_select_disc_skin("cd-graphite-square".into());
        assert!(!w.get_jewel_case_active());
        assert!(w.get_skin_active());
        w.invoke_select_disc_skin("invalid-skin-id".into());
        assert!(!w.get_jewel_case_active());
        assert!(!w.get_skin_active());

        // Settings spin speed clamping & Escape priority chain
        w.set_spin_speed_rpm(999);
        w.invoke_settings_changed();
        assert_eq!(app.settings.borrow().spin_speed_rpm, MAX_SPIN_SPEED_RPM);

        w.set_settings_open(true);
        w.set_eq_save_open(true);
        w.set_eq_preset_dropdown_open(true);
        // Escape 1: closes eq-save-open first (keeps settings open)
        dispatch_key(w, slint::platform::Key::Escape);
        assert!(!w.get_eq_save_open());
        assert!(w.get_settings_open());
        // Escape 2: closes eq-preset-dropdown-open
        dispatch_key(w, slint::platform::Key::Escape);
        assert!(!w.get_eq_preset_dropdown_open());
        assert!(w.get_settings_open());
        // Escape 3: closes settings-open
        dispatch_key(w, slint::platform::Key::Escape);
        assert!(!w.get_settings_open());

        // Real Down/Escape keys navigate & dismiss Radio suggestions dropdown
        w.invoke_select_view_mode(5);
        w.invoke_toggle_radio_facet(1);
        assert!(w.get_radio_suggestions().row_count() > 0);
        dispatch_key(w, slint::platform::Key::DownArrow);
        assert_eq!(w.get_radio_suggestion_index(), 0);
        dispatch_key(w, slint::platform::Key::Escape);
        assert_eq!(w.get_radio_suggestions().row_count(), 0);
        });
    }

    #[test]
    fn headless_album_song_playback_queues_only_clicked_song() {
        run_on_slint_test_thread(|| {
            let app = HeadlessApp::new_with_library(true);
            let w = &app.win;

            // Open Albums view and drill into "Kind of Blue" (2 tracks)
            w.invoke_select_view_mode(1);
            let kob_album_id = (0..w.get_albums_list().row_count())
                .filter_map(|i| w.get_albums_list().row_data(i))
                .find(|a| a.title.as_str() == "Kind of Blue")
                .expect("Kind of Blue album present")
                .album_id;
            w.invoke_open_album(kob_album_id.clone());
            assert_eq!(w.get_album_detail_tracks().row_count(), 2);

            // Play the second song directly from album view -> queue must contain ONLY that single song
            let second_track = w.get_album_detail_tracks().row_data(1).unwrap();
            assert_eq!(second_track.title.as_str(), "Blue in Green");
            w.invoke_play_song(second_track.track_id.clone());

            assert!(w.get_playing());
            assert_eq!(w.get_track_title().as_str(), "Blue in Green");
            assert!(w.get_album_detail_tracks().row_data(1).unwrap().active);
            assert!(!w.get_album_detail_tracks().row_data(0).unwrap().active);

            // Toggling favorite inside album detail updates heart live
            assert!(!w.get_album_detail_tracks().row_data(1).unwrap().favorite);
            w.invoke_toggle_favorite(second_track.track_id.clone());
            assert!(w.get_album_detail_tracks().row_data(1).unwrap().favorite);

            // Switch to Queue view -> only 1 song in queue, not the whole 4-track library
            w.invoke_select_view_mode(0);
            assert_eq!(w.get_queue_total_rows(), 1);
            assert_eq!(
                w.get_queue_tracks().row_data(0).unwrap().title.as_str(),
                "Blue in Green"
            );

            // Playing the whole album via Play button still queues all 2 tracks of the album
            w.invoke_select_view_mode(1);
            w.invoke_open_album(kob_album_id.clone());
            w.invoke_play_album(kob_album_id);
            assert!(w.get_album_detail_tracks().row_data(0).unwrap().active);
            w.invoke_select_view_mode(0);
            assert_eq!(w.get_queue_total_rows(), 2);

            // Playing a song from All Songs still queues the full All Songs list
            w.invoke_select_view_mode(2);
            let first_song_id = w.get_songs_list().row_data(0).unwrap().track_id;
            w.invoke_play_song(first_song_id);
            w.invoke_select_view_mode(0);
            assert_eq!(w.get_queue_total_rows(), 4);
        });
    }

    #[test]
    fn headless_system_default_audio_device_change_updates_playback_and_ui() {
        run_on_slint_test_thread(|| {
            let cap = musicspin_core::audio::output::CaptureAudioProvider::new();
            cap.set_default_device("dev-1", "Speakers");
            let app = HeadlessApp::new_with_provider(true, Arc::new(cap.clone()));
            let w = &app.win;

            // Start playback with Output set to System default (None)
            w.invoke_toggle_play();
            assert!(w.get_playing());
            assert!(
                w.get_format_details_and_device()
                    .as_str()
                    .contains("Speakers"),
                "expected Speakers in status bar, got {}",
                w.get_format_details_and_device()
            );

            // OS default changes to Headphones -> UI sync switches stream & updates status bar
            cap.set_default_device("dev-2", "Headphones");
            sync_playback_to_ui(w, &mut app.ui_state.borrow_mut());
            assert!(w.get_playing());
            assert!(
                w.get_format_details_and_device()
                    .as_str()
                    .contains("Headphones"),
                "expected Headphones in status bar, got {}",
                w.get_format_details_and_device()
            );

            // Selecting an explicit device pins output so OS default changes do not override it
            {
                let mut st = app.ui_state.borrow_mut();
                st.output_devices = vec![None, Some("Studio DAC".to_string())];
            }
            w.invoke_select_output_device(1);
            assert!(w
                .get_format_details_and_device()
                .as_str()
                .contains("Studio DAC"));

            cap.set_default_device("dev-3", "Bluetooth");
            sync_playback_to_ui(w, &mut app.ui_state.borrow_mut());
            assert!(w
                .get_format_details_and_device()
                .as_str()
                .contains("Studio DAC"));
        });
    }

    #[test]
    fn headless_updates_settings_toggle_and_full_update_flow() {
        use musicspin_core::updater::PlatformTarget;
        use sha2::{Digest, Sha256};
        use std::io::{BufRead, BufReader, Cursor, Write};
        use std::net::TcpListener;

        run_on_slint_test_thread(|| {
            let app = HeadlessApp::new_with_library(false);
            let w = &app.win;

            // Default startup checks setting is enabled and persists when toggled
            assert!(w.get_check_updates_at_startup());
            assert_eq!(w.get_update_status_kind(), 0);
            assert_eq!(w.get_update_status_title().as_str(), "No checks yet");

            w.set_check_updates_at_startup(false);
            w.invoke_settings_changed();
            assert!(!app.settings.borrow().check_updates_at_startup);
            let persisted = AppSettings::load(&app.settings_path).unwrap();
            assert!(!persisted.check_updates_at_startup);

            // Set up a mock portable install dir with user data, bundled skin, and custom skin in .usrdata/skins
            let portable = app._tmp.path().join("portable-install");
            let usrdata = portable.join(".usrdata");
            let bundled_skin = portable.join("skins").join("cd-graphite-square");
            let user_custom_skin = usrdata.join("skins").join("custom-vinyl");
            std::fs::create_dir_all(&usrdata).unwrap();
            std::fs::create_dir_all(&bundled_skin).unwrap();
            std::fs::create_dir_all(&user_custom_skin).unwrap();
            std::fs::write(portable.join("musicspin-nano.exe"), b"old-binary-1.0.2").unwrap();
            std::fs::write(bundled_skin.join("base.svg"), b"<svg>old-bundled</svg>").unwrap();
            std::fs::write(usrdata.join("settings.json"), r#"{"Theme":"dark"}"#).unwrap();
            std::fs::write(user_custom_skin.join("base.svg"), b"<svg>custom</svg>").unwrap();

            // Build mock ZIP release archive
            let mut zip_buf = Cursor::new(Vec::new());
            {
                let mut zw = zip::ZipWriter::new(&mut zip_buf);
                let opts = zip::write::SimpleFileOptions::default();
                zw.start_file(r"musicspin-nano\musicspin-nano.exe", opts)
                    .unwrap();
                zw.write_all(b"new-binary-1.0.3").unwrap();
                zw.start_file(r"musicspin-nano\skins\cd-graphite-square\base.svg", opts)
                    .unwrap();
                zw.write_all(b"<svg>new-bundled</svg>").unwrap();
                zw.finish().unwrap();
            }
            let zip_bytes = zip_buf.into_inner();
            let digest: String = Sha256::digest(&zip_bytes)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            let asset_name = "musicspin-nano-v1.0.3-windows-x86_64.zip";
            let sums = format!("{digest}  {asset_name}\n");

            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let base = format!("http://{addr}");
            let release_json = format!(
                r#"{{
                    "tag_name": "v1.0.3",
                    "draft": false,
                    "prerelease": false,
                    "assets": [
                        {{
                            "name": "{asset_name}",
                            "browser_download_url": "{base}/{asset_name}",
                            "size": {}
                        }},
                        {{
                            "name": "SHA256SUMS.txt",
                            "browser_download_url": "{base}/SHA256SUMS.txt",
                            "size": {}
                        }}
                    ]
                }}"#,
                zip_bytes.len(),
                sums.len()
            );

            let routes = [
                (
                    "/latest".to_string(),
                    "application/json".to_string(),
                    release_json.into_bytes(),
                ),
                (
                    "/SHA256SUMS.txt".to_string(),
                    "text/plain".to_string(),
                    sums.into_bytes(),
                ),
                (
                    format!("/{asset_name}"),
                    "application/zip".to_string(),
                    zip_bytes,
                ),
            ];
            let server = thread::spawn(move || {
                for _ in 0..3 {
                    let (mut stream, _) = listener.accept().unwrap();
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut req_line = String::new();
                    reader.read_line(&mut req_line).unwrap();
                    loop {
                        let mut hdr = String::new();
                        if reader.read_line(&mut hdr).is_err() || hdr.trim().is_empty() {
                            break;
                        }
                    }
                    let path = req_line.split_whitespace().nth(1).unwrap_or("/");
                    let (_, ct, body) = routes.iter().find(|(p, _, _)| p == path).unwrap();
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    stream.write_all(header.as_bytes()).unwrap();
                    stream.write_all(body).unwrap();
                }
            });

            {
                let mut st = app.ui_state.borrow_mut();
                st.updater = UpdateController::with_test_config(
                    "1.0.2",
                    format!("{base}/latest"),
                    PlatformTarget::WINDOWS_X86_64,
                    portable.clone(),
                    usrdata.join("updates"),
                );
                st.updater.sync_to_ui(w);
            }

            // Trigger manual check from Settings -> opens Update available dialog
            w.set_settings_open(true);
            w.set_settings_tab(4);
            w.invoke_check_for_updates();
            assert!(w.get_update_check_busy());

            let deadline = Instant::now() + Duration::from_secs(5);
            while w.get_update_check_busy() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
                app.ui_state.borrow_mut().updater.poll(w);
            }
            assert!(!w.get_update_check_busy());
            assert_eq!(w.get_update_dialog_mode(), 1);
            assert_eq!(w.get_update_available_version().as_str(), "1.0.3");
            assert!(!w.get_settings_open());

            // Clicking Later closes dialog but keeps available status in Settings
            w.invoke_dismiss_update_dialog();
            assert_eq!(w.get_update_dialog_mode(), 0);
            assert_eq!(w.get_update_status_kind(), 3);
            w.invoke_open_update_action();
            assert_eq!(w.get_update_dialog_mode(), 1);

            // Confirming update downloads, verifies, installs and shows Update installed dialog
            w.invoke_confirm_update();
            assert_eq!(w.get_update_dialog_mode(), 2);

            let deadline = Instant::now() + Duration::from_secs(5);
            while w.get_update_dialog_mode() == 2 && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
                app.ui_state.borrow_mut().updater.poll(w);
            }
            server.join().unwrap();

            assert_eq!(w.get_update_dialog_mode(), 4);
            assert_eq!(w.get_update_status_kind(), 5);
            assert_eq!(
                std::fs::read(portable.join("musicspin-nano.exe")).unwrap(),
                b"new-binary-1.0.3"
            );
            assert_eq!(
                std::fs::read(bundled_skin.join("base.svg")).unwrap(),
                b"<svg>new-bundled</svg>"
            );
            assert_eq!(
                std::fs::read_to_string(usrdata.join("settings.json")).unwrap(),
                r#"{"Theme":"dark"}"#
            );
            assert_eq!(
                std::fs::read(user_custom_skin.join("base.svg")).unwrap(),
                b"<svg>custom</svg>"
            );

            // Clicking Restart now queues restart executable cleanly
            w.invoke_restart_for_update();
            assert_eq!(
                app.ui_state.borrow().restart_exe_on_exit.as_deref(),
                Some(portable.join("musicspin-nano.exe").as_path())
            );
        });
    }

    #[test]
    fn headless_updates_startup_failure_is_quiet_and_manual_check_handles_error_and_up_to_date() {
        use musicspin_core::updater::PlatformTarget;
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;

        run_on_slint_test_thread(|| {
            let app = HeadlessApp::new_with_library(false);
            let w = &app.win;

            // Bind and immediately drop a listener to get a guaranteed refused port
            let closed_port = TcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap()
                .port();

            {
                let mut st = app.ui_state.borrow_mut();
                st.updater = UpdateController::with_test_config(
                    "1.0.2",
                    format!("http://127.0.0.1:{closed_port}/latest"),
                    PlatformTarget::WINDOWS_X86_64,
                    app._tmp.path().to_path_buf(),
                    app._tmp.path().join("updates"),
                );
                st.updater.sync_to_ui(w);
                st.updater.start_check(w, false);
            }

            let deadline = Instant::now() + Duration::from_secs(5);
            while w.get_update_check_busy() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
                app.ui_state.borrow_mut().updater.poll(w);
            }
            // Startup check failure stays quiet (no modal) but records error in Settings
            assert_eq!(w.get_update_dialog_mode(), 0);
            assert_eq!(w.get_update_status_kind(), 4);

            // Manual check failure opens the Check failed dialog and Escape dismisses it
            w.invoke_check_for_updates();
            let deadline = Instant::now() + Duration::from_secs(5);
            while w.get_update_check_busy() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
                app.ui_state.borrow_mut().updater.poll(w);
            }
            assert_eq!(w.get_update_dialog_mode(), 3);
            assert_eq!(w.get_update_error_title().as_str(), "Check failed");
            dispatch_key(w, slint::platform::Key::Escape);
            assert_eq!(w.get_update_dialog_mode(), 0);

            // Manual check against same version reports up to date without modal
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let body = r#"{"tag_name":"v1.0.2","draft":false,"prerelease":false,"assets":[]}"#;
            let server = thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                let _ = reader.read_line(&mut line);
                loop {
                    let mut hdr = String::new();
                    if reader.read_line(&mut hdr).is_err() || hdr.trim().is_empty() {
                        break;
                    }
                }
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                stream.write_all(header.as_bytes()).unwrap();
                stream.write_all(body.as_bytes()).unwrap();
            });

            {
                let mut st = app.ui_state.borrow_mut();
                st.updater = UpdateController::with_test_config(
                    "1.0.2",
                    format!("http://{addr}/latest"),
                    PlatformTarget::WINDOWS_X86_64,
                    app._tmp.path().to_path_buf(),
                    app._tmp.path().join("updates"),
                );
                st.updater.sync_to_ui(w);
            }
            w.invoke_check_for_updates();
            let deadline = Instant::now() + Duration::from_secs(5);
            while w.get_update_check_busy() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
                app.ui_state.borrow_mut().updater.poll(w);
            }
            server.join().unwrap();

            assert_eq!(w.get_update_dialog_mode(), 0);
            assert_eq!(w.get_update_status_kind(), 2);
            assert_eq!(w.get_update_status_title().as_str(), "You’re up to date");
            assert_eq!(
                w.get_update_status_subtitle().as_str(),
                "Last checked just now"
            );
        });
    }
}
