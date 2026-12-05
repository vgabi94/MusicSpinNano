use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use musicspin_core::db::LibraryDb;
use musicspin_core::paths::DataDirectory;
use musicspin_core::settings::AppSettings;
use slint::winit_030::WinitWindowAccessor;
use slint::{Color, LogicalSize, ModelRc, SharedString, Timer, TimerMode, VecModel};

slint::include_modules!();

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let data_dir = DataDirectory::resolve(None);
    data_dir.ensure_exists()?;
    let settings_path = data_dir.settings_file();
    let settings = Rc::new(RefCell::new(AppSettings::load(&settings_path)?));
    let db = Rc::new(RefCell::new(LibraryDb::open(&data_dir.library_db())?));

    let window = MainWindow::new()?;
    apply_settings_to_ui(&window, &settings.borrow());
    refresh_library_summary(&window, &db.borrow());
    load_queue_items(&window, &db.borrow(), false);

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
        window.on_select_queue_mode(move |mode| {
            if let Some(win) = weak.upgrade() {
                win.set_queue_mode(mode);
                let is_radio = mode == 2;
                win.set_radio_on_air(is_radio);
                if is_radio {
                    win.set_accent(Color::from_rgb_u8(212, 162, 78));
                } else {
                    win.set_accent(Color::from_rgb_u8(232, 106, 60));
                }
                load_queue_items(&win, &db.borrow(), is_radio);
            }
        });
    }
    {
        let weak = window.as_weak();
        let db = Rc::clone(&db);
        window.on_end_radio(move || {
            if let Some(win) = weak.upgrade() {
                win.set_radio_on_air(false);
                win.set_queue_mode(0);
                win.set_accent(Color::from_rgb_u8(232, 106, 60));
                load_queue_items(&win, &db.borrow(), false);
            }
        });
    }
    {
        let weak = window.as_weak();
        let db = Rc::clone(&db);
        window.on_select_menu_item(move |item| {
            if let Some(win) = weak.upgrade() {
                match item.as_str() {
                    "albums" => {
                        win.set_queue_open(true);
                        win.window().set_size(LogicalSize::new(540.0, 334.0));
                        win.set_queue_mode(1);
                        win.set_radio_on_air(false);
                        load_queue_items(&win, &db.borrow(), false);
                    }
                    "playlists" | "favorites" => {
                        win.set_queue_open(true);
                        win.window().set_size(LogicalSize::new(540.0, 334.0));
                        win.set_queue_mode(0);
                        win.set_radio_on_air(false);
                        load_queue_items(&win, &db.borrow(), false);
                    }
                    "radio" => {
                        win.set_queue_open(true);
                        win.window().set_size(LogicalSize::new(540.0, 334.0));
                        win.set_queue_mode(2);
                        win.set_radio_on_air(true);
                        load_queue_items(&win, &db.borrow(), true);
                    }
                    "open-folder" => {
                        win.set_settings_tab(1);
                        win.set_settings_open(true);
                    }
                    _ => {}
                }
            }
        });
    }
    {
        let weak = window.as_weak();
        let settings = Rc::clone(&settings);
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
        });
    }
    {
        let weak = window.as_weak();
        let db = Rc::clone(&db);
        window.on_rescan_library(move || {
            if let Some(win) = weak.upgrade() {
                let _ = db.borrow().scan_all_folders();
                refresh_library_summary(&win, &db.borrow());
                load_queue_items(&win, &db.borrow(), win.get_radio_on_air());
            }
        });
    }

    window.run()?;
    Ok(())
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

fn load_queue_items(win: &MainWindow, db: &LibraryDb, radio: bool) {
    if let Ok(tracks) = db.list_tracks(50) {
        if !tracks.is_empty() {
            let items: Vec<QueueTrackItem> = tracks
                .iter()
                .enumerate()
                .map(|(i, t)| QueueTrackItem {
                    index_label: SharedString::from(format!("{:02}", i + 1)),
                    title: SharedString::from(t.title.as_str()),
                    artist: SharedString::from(t.artist.as_str()),
                    duration: SharedString::from(format_duration(t.duration_seconds)),
                    active: i == 0,
                    dimmed: radio && i > 0,
                })
                .collect();
            win.set_track_title(SharedString::from(tracks[0].title.as_str()));
            win.set_track_artist(SharedString::from(tracks[0].artist.as_str()));
            win.set_queue_header_title(SharedString::from(if radio {
                "Whole library"
            } else {
                "Library"
            }));
            win.set_radio_pool_text(SharedString::from(format!("{} tracks", tracks.len())));
            win.set_queue_tracks(ModelRc::new(VecModel::from(items)));
            return;
        }
    }

    // Starter preview items when the library is empty so the skin renders cleanly on first launch
    let items = if radio {
        win.set_track_title("Blue in Green".into());
        win.set_track_artist("Miles Davis".into());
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

fn sample(idx: &str, title: &str, artist: &str, dur: &str, active: bool, dimmed: bool) -> QueueTrackItem {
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
