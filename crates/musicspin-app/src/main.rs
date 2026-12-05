use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use musicspin_core::accent::{AccentPalette, Rgb};
use musicspin_core::covers;
use musicspin_core::db::{LibraryDb, TrackRecord};
use musicspin_core::paths::DataDirectory;
use musicspin_core::settings::AppSettings;
use slint::winit_030::WinitWindowAccessor;
use slint::{
    Color, Image, LogicalSize, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, Timer,
    TimerMode, VecModel,
};

slint::include_modules!();

struct AppState {
    tracks: Vec<TrackRecord>,
    current_index: usize,
    current_accent: AccentPalette,
    covers_dir: PathBuf,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let data_dir = DataDirectory::resolve(None);
    data_dir.ensure_exists()?;
    let settings_path = data_dir.settings_file();
    let settings = Rc::new(RefCell::new(AppSettings::load(&settings_path)?));
    let db = Rc::new(RefCell::new(LibraryDb::open(&data_dir.library_db())?));
    let state = Rc::new(RefCell::new(AppState {
        tracks: Vec::new(),
        current_index: 0,
        current_accent: AccentPalette::default(),
        covers_dir: data_dir.covers_dir(),
    }));

    let window = MainWindow::new()?;
    apply_settings_to_ui(&window, &settings.borrow());
    refresh_library_summary(&window, &db.borrow());
    reload_queue(&window, &db.borrow(), &mut state.borrow_mut(), false);

    // Disc rotation timer (the only animation Nano runs)
    let spin_timer = Timer::default();
    {
        let weak = window.as_weak();
        let settings = Rc::clone(&settings);
        spin_timer.start(TimerMode::Repeated, Duration::from_millis(16), move || {
            let Some(win) = weak.upgrade() else { return };
            if !win.get_playing() {
                return;
            }
            let s = settings.borrow();
            let deg_per_sec = (s.record_speed_rpm / 60.0) * 360.0 * (s.spin_scale / 100.0);
            let next = (win.get_disc_angle() + (deg_per_sec * 0.016) as f32) % 360.0;
            win.set_disc_angle(next);
        });
    }

    // Window controls
    {
        let weak = window.as_weak();
        window.on_window_close(move || {
            if let Some(win) = weak.upgrade() {
                let _ = win.hide();
            }
        });
    }
    {
        let weak = window.as_weak();
        window.on_window_minimize(move || {
            if let Some(win) = weak.upgrade() {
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

    // Playback & transport controls
    {
        let weak = window.as_weak();
        window.on_toggle_play(move || {
            if let Some(win) = weak.upgrade() {
                win.set_playing(!win.get_playing());
            }
        });
    }
    {
        let weak = window.as_weak();
        let state = Rc::clone(&state);
        window.on_select_track(move |idx| {
            let Some(win) = weak.upgrade() else { return };
            let mut st = state.borrow_mut();
            let idx = idx.max(0) as usize;
            if idx < st.tracks.len() {
                st.current_index = idx;
                sync_active_track(&win, &mut st, win.get_radio_on_air());
            }
        });
    }
    {
        let weak = window.as_weak();
        let state = Rc::clone(&state);
        window.on_prev_track(move || {
            let Some(win) = weak.upgrade() else { return };
            let mut st = state.borrow_mut();
            if st.tracks.is_empty() {
                return;
            }
            st.current_index = if st.current_index == 0 {
                st.tracks.len() - 1
            } else {
                st.current_index - 1
            };
            sync_active_track(&win, &mut st, win.get_radio_on_air());
        });
    }
    {
        let weak = window.as_weak();
        let state = Rc::clone(&state);
        window.on_next_track(move || {
            let Some(win) = weak.upgrade() else { return };
            let mut st = state.borrow_mut();
            if st.tracks.is_empty() {
                return;
            }
            st.current_index = (st.current_index + 1) % st.tracks.len();
            sync_active_track(&win, &mut st, win.get_radio_on_air());
        });
    }
    {
        let weak = window.as_weak();
        let settings = Rc::clone(&settings);
        let path = settings_path.clone();
        window.on_toggle_shuffle(move || {
            if let Some(win) = weak.upgrade() {
                let next = !win.get_shuffle();
                win.set_shuffle(next);
                settings.borrow_mut().shuffle = next;
                let _ = settings.borrow().save(&path);
            }
        });
    }
    {
        let weak = window.as_weak();
        let settings = Rc::clone(&settings);
        let path = settings_path.clone();
        window.on_toggle_exclusive(move || {
            if let Some(win) = weak.upgrade() {
                let next = !win.get_exclusive_mode();
                win.set_exclusive_mode(next);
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
                    .set_size(LogicalSize::new(if open { 540.0 } else { 264.0 }, 334.0));
            }
        });
    }
    {
        let weak = window.as_weak();
        let db = Rc::clone(&db);
        let state = Rc::clone(&state);
        window.on_select_queue_mode(move |mode| {
            if let Some(win) = weak.upgrade() {
                win.set_queue_mode(mode);
                let is_radio = mode == 2;
                win.set_radio_on_air(is_radio);
                reload_queue(&win, &db.borrow(), &mut state.borrow_mut(), is_radio);
            }
        });
    }
    {
        let weak = window.as_weak();
        let db = Rc::clone(&db);
        let state = Rc::clone(&state);
        window.on_end_radio(move || {
            if let Some(win) = weak.upgrade() {
                win.set_radio_on_air(false);
                win.set_queue_mode(0);
                reload_queue(&win, &db.borrow(), &mut state.borrow_mut(), false);
            }
        });
    }
    {
        let weak = window.as_weak();
        let db = Rc::clone(&db);
        let state = Rc::clone(&state);
        window.on_select_menu_item(move |item| {
            if let Some(win) = weak.upgrade() {
                match item.as_str() {
                    "albums" => {
                        win.set_queue_open(true);
                        win.window().set_size(LogicalSize::new(540.0, 334.0));
                        win.set_queue_mode(1);
                        win.set_radio_on_air(false);
                        reload_queue(&win, &db.borrow(), &mut state.borrow_mut(), false);
                    }
                    "playlists" | "favorites" => {
                        win.set_queue_open(true);
                        win.window().set_size(LogicalSize::new(540.0, 334.0));
                        win.set_queue_mode(0);
                        win.set_radio_on_air(false);
                        reload_queue(&win, &db.borrow(), &mut state.borrow_mut(), false);
                    }
                    "radio" => {
                        win.set_queue_open(true);
                        win.window().set_size(LogicalSize::new(540.0, 334.0));
                        win.set_queue_mode(2);
                        win.set_radio_on_air(true);
                        reload_queue(&win, &db.borrow(), &mut state.borrow_mut(), true);
                    }
                    "open-folder" => {
                        pick_and_scan_folder(&win, &db.borrow(), &mut state.borrow_mut());
                    }
                    _ => {}
                }
            }
        });
    }
    {
        let weak = window.as_weak();
        let db = Rc::clone(&db);
        let state = Rc::clone(&state);
        window.on_add_folder(move || {
            if let Some(win) = weak.upgrade() {
                pick_and_scan_folder(&win, &db.borrow(), &mut state.borrow_mut());
            }
        });
    }
    {
        let weak = window.as_weak();
        let settings = Rc::clone(&settings);
        let state = Rc::clone(&state);
        let path = settings_path.clone();
        window.on_settings_changed(move || {
            let Some(win) = weak.upgrade() else { return };
            let mut s = settings.borrow_mut();
            s.theme = if win.get_dark_theme() { "dark" } else { "light" }.to_string();
            s.record_speed_rpm = match win.get_speed_index() {
                1 => 33.333,
                2 => 45.0,
                _ => 16.667,
            };
            s.spin_scale = f64::from(win.get_spin_scale());
            s.exclusive_mode = win.get_exclusive_mode();
            s.normalization = if win.get_volume_levelling() { "auto" } else { "off" }.to_string();
            s.volume_in_decibels = win.get_volume_in_db();
            s.watch_library = win.get_watch_library();
            s.equalizer_enabled = win.get_eq_enabled();
            let _ = s.save(&path);

            let palette = state.borrow().current_accent;
            apply_accent_to_ui(&win, palette);
        });
    }
    {
        let weak = window.as_weak();
        let db = Rc::clone(&db);
        let state = Rc::clone(&state);
        window.on_rescan_library(move || {
            if let Some(win) = weak.upgrade() {
                let _ = db.borrow().scan_all_folders();
                refresh_library_summary(&win, &db.borrow());
                reload_queue(&win, &db.borrow(), &mut state.borrow_mut(), win.get_radio_on_air());
            }
        });
    }

    window.run()?;
    Ok(())
}

fn pick_and_scan_folder(win: &MainWindow, db: &LibraryDb, state: &mut AppState) {
    if let Some(folder) = rfd::FileDialog::new().pick_folder() {
        if db.add_folder(&folder).is_ok() {
            let _ = db.scan_all_folders();
            refresh_library_summary(win, db);
            reload_queue(win, db, state, win.get_radio_on_air());
        }
    }
}

fn apply_settings_to_ui(win: &MainWindow, s: &AppSettings) {
    win.set_dark_theme(s.is_dark());
    win.set_exclusive_mode(s.exclusive_mode);
    win.set_shuffle(s.shuffle);
    win.set_speed_index(if (s.record_speed_rpm - 45.0).abs() < 0.5 {
        2
    } else if (s.record_speed_rpm - 33.333).abs() < 0.5 {
        1
    } else {
        0
    });
    win.set_spin_scale(s.spin_scale.round().clamp(10.0, 100.0) as i32);
    win.set_volume_levelling(!s.normalization.eq_ignore_ascii_case("off"));
    win.set_volume_in_db(s.volume_in_decibels);
    win.set_watch_library(s.watch_library);
    win.set_eq_enabled(s.equalizer_enabled);
    win.set_output_device_label(SharedString::from(
        s.output_device.as_deref().unwrap_or("System default"),
    ));
}

fn refresh_library_summary(win: &MainWindow, db: &LibraryDb) {
    if let Ok(stats) = db.stats() {
        let label = if stats.folders == 0 {
            "No folders added".to_string()
        } else {
            format!("{} folders · {} tracks", stats.folders, stats.tracks)
        };
        win.set_folders_summary(SharedString::from(label));
    }
}

fn reload_queue(win: &MainWindow, db: &LibraryDb, state: &mut AppState, radio: bool) {
    if let Ok(tracks) = db.list_tracks(200) {
        if !tracks.is_empty() {
            state.tracks = tracks;
            if state.current_index >= state.tracks.len() {
                state.current_index = 0;
            }
            win.set_queue_header_title(SharedString::from(if radio {
                "Whole library"
            } else {
                &state.tracks[state.current_index].album
            }));
            win.set_radio_pool_text(SharedString::from(format!("{} tracks", state.tracks.len())));
            sync_active_track(win, state, radio);
            return;
        }
    }

    state.tracks.clear();
    state.current_index = 0;
    state.current_accent = AccentPalette::default();
    win.set_has_cover(false);
    apply_accent_to_ui(win, state.current_accent);

    // Starter preview items when no music folder has been added yet
    let items = if radio {
        win.set_track_title("Blue in Green".into());
        win.set_track_artist("Miles Davis".into());
        win.set_total_text("5:27".into());
        win.set_queue_header_title("Whole library".into());
        win.set_radio_pool_text("0 tracks (add folder)".into());
        vec![
            sample("01", "Blue in Green", "Miles Davis", "5:27", true, false),
            sample("02", "Peace Piece", "Bill Evans", "6:42", false, true),
            sample("03", "Naima", "John Coltrane", "4:21", false, true),
            sample("04", "In a Silent Way", "Miles Davis", "4:10", false, true),
        ]
    } else {
        win.set_track_title("Nightcall".into());
        win.set_track_artist("Kavinsky".into());
        win.set_total_text("4:18".into());
        win.set_queue_header_title("Queue".into());
        vec![
            sample("01", "Prelude", "Kavinsky", "1:54", false, false),
            sample("02", "Nightcall", "Kavinsky", "4:18", true, false),
            sample("03", "Odd Look", "Kavinsky", "4:12", false, false),
            sample("04", "Roadgame", "Kavinsky", "3:44", false, false),
        ]
    };
    win.set_queue_tracks(ModelRc::new(VecModel::from(items)));
}

fn sync_active_track(win: &MainWindow, state: &mut AppState, radio: bool) {
    let Some(active) = state.tracks.get(state.current_index).cloned() else {
        return;
    };

    win.set_track_title(SharedString::from(active.title.as_str()));
    win.set_track_artist(SharedString::from(active.artist.as_str()));
    win.set_elapsed_text("0:00".into());
    win.set_total_text(SharedString::from(format_duration(active.duration_seconds)));
    win.set_progress(0.0);
    if !radio {
        win.set_queue_header_title(SharedString::from(active.album.as_str()));
    }

    match covers::load_or_cache_cover(&state.covers_dir, &active.album_id, Path::new(&active.path))
    {
        Ok(Some(decoded)) => {
            let buffer = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
                &decoded.rgba,
                decoded.width,
                decoded.height,
            );
            win.set_cover_image(Image::from_rgba8(buffer));
            win.set_has_cover(true);
            state.current_accent = decoded.accent;
        }
        _ => {
            win.set_has_cover(false);
            state.current_accent = AccentPalette::default();
        }
    }
    apply_accent_to_ui(win, state.current_accent);

    let items: Vec<QueueTrackItem> = state
        .tracks
        .iter()
        .enumerate()
        .map(|(i, t)| QueueTrackItem {
            index_label: SharedString::from(format!("{:02}", i + 1)),
            title: SharedString::from(t.title.as_str()),
            artist: SharedString::from(t.artist.as_str()),
            duration: SharedString::from(format_duration(t.duration_seconds)),
            active: i == state.current_index,
            dimmed: radio && i > state.current_index,
        })
        .collect();
    win.set_queue_tracks(ModelRc::new(VecModel::from(items)));
}

fn apply_accent_to_ui(win: &MainWindow, palette: AccentPalette) {
    let rgb: Rgb = if win.get_dark_theme() {
        palette.dark
    } else {
        palette.light
    };
    win.set_accent(Color::from_rgb_u8(rgb.r, rgb.g, rgb.b));
}

fn sample(
    idx: &str,
    title: &str,
    artist: &str,
    dur: &str,
    active: bool,
    dimmed: bool,
) -> QueueTrackItem {
    QueueTrackItem {
        index_label: idx.into(),
        title: title.into(),
        artist: artist.into(),
        duration: dur.into(),
        active,
        dimmed,
    }
}

fn format_duration(seconds: f64) -> String {
    if seconds <= 0.0 {
        return "--:--".to_string();
    }
    let total = seconds.round() as u64;
    format!("{}:{:02}", total / 60, total % 60)
}
