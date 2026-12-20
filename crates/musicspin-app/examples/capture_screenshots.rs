use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use musicspin_core::accent::{pick_from_rgba, AccentPalette};
use musicspin_core::audio::equalizer::BAND_LABELS;
use musicspin_core::radio::{RadioToken, RadioTokenKind};
use musicspin_core::skins::{discover_skins_from_dirs, find_skin_by_id, DiscSkin, JEWEL_CASE_SKIN_ID};
use slint::{
    Color, Image, LogicalSize, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, Timer,
    VecModel,
};

slint::include_modules!();

#[derive(Clone, Copy)]
enum CoverTheme {
    Solstice,    // Warm terracotta / amber sun + deep navy rings
    Cobalt,      // Glacier cyan / cobalt diagonal prisms
    PaperGold,   // Crimson / burnished gold concentric circles
    AnalogDrift, // Violet / magenta geometric horizon
    Botanical,   // Deep emerald / sage / warm cream minimalist arcs
    Magnetic,    // Slate / teal / silver polar lines
    Velvet,      // Indigo / rose-coral layered waves
}

fn hash_noise(x: u32, y: u32) -> f32 {
    let mut n = x.wrapping_mul(374761393).wrapping_add(y.wrapping_mul(668265263));
    n = (n ^ (n >> 13)).wrapping_mul(1274126177);
    let v = (n ^ (n >> 16)) & 0xFFFF;
    (v as f32 / 65535.0) - 0.5
}

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t.clamp(0.0, 1.0)
}

fn lerp_rgb(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    [lerp(a[0], b[0], t), lerp(a[1], b[1], t), lerp(a[2], b[2], t)]
}

fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn generate_cover_rgba(theme: CoverTheme, size: u32) -> Vec<u8> {
    let mut rgba = vec![0u8; (size * size * 4) as usize];
    let s = size as f32;

    for y in 0..size {
        for x in 0..size {
            let u = (x as f32 + 0.5) / s; // 0..1
            let v = (y as f32 + 0.5) / s; // 0..1
            let dx = u - 0.5;
            let dy = v - 0.5;
            let r = (dx * dx + dy * dy).sqrt();
            let angle = dy.atan2(dx);

            let mut col = match theme {
                CoverTheme::Solstice => {
                    // Deep indigo-charcoal sky fading to warm burnt umber
                    let bg = lerp_rgb([18.0, 22.0, 38.0], [54.0, 28.0, 32.0], (v * 1.15).clamp(0.0, 1.0));
                    // Large warm coral-amber sun offset slightly upper-right
                    let sdx = u - 0.56;
                    let sdy = v - 0.42;
                    let sr = (sdx * sdx + sdy * sdy).sqrt();
                    let glow = (-sr * 3.4).exp();
                    let mut c = lerp_rgb(bg, [242.0, 118.0, 62.0], glow * 0.55);

                    let sun = 1.0 - smoothstep(0.235, 0.242, sr);
                    let sun_col = lerp_rgb([255.0, 198.0, 102.0], [232.0, 92.0, 52.0], (v - 0.18) * 1.9);
                    c = lerp_rgb(c, sun_col, sun);

                    // Diagonal Bauhaus architectural band
                    let band = 1.0 - smoothstep(0.0, 0.006, (v - (0.64 + (u - 0.5) * 0.22)).abs() - 0.09);
                    let lower = smoothstep(0.62, 0.63, v + (u - 0.5) * 0.18);
                    c = lerp_rgb(c, [16.0, 20.0, 32.0], lower * 0.85);
                    c = lerp_rgb(c, [240.0, 146.0, 74.0], band * 0.22);

                    // Crisp concentric orbital rings
                    for ring_r in [0.33f32, 0.41] {
                        let ring = 1.0 - smoothstep(0.002, 0.0055, (r - ring_r).abs());
                        c = lerp_rgb(c, [255.0, 222.0, 178.0], ring * 0.52);
                    }
                    c
                }
                CoverTheme::Cobalt => {
                    // Midnight slate to vibrant cobalt-cyan
                    let bg = lerp_rgb([12.0, 22.0, 44.0], [24.0, 64.0, 118.0], u * 0.6 + v * 0.6);
                    let mut c = bg;

                    // Translucent diagonal prism shards
                    let d1 = u * 0.72 + v * 0.68;
                    let p1 = smoothstep(0.48, 0.49, d1) * (1.0 - smoothstep(0.76, 0.77, d1));
                    c = lerp_rgb(c, [58.0, 178.0, 232.0], p1 * 0.62);

                    let d2 = u * 0.62 - v * 0.78 + 0.52;
                    let p2 = smoothstep(0.32, 0.33, d2) * (1.0 - smoothstep(0.56, 0.57, d2));
                    c = lerp_rgb(c, [142.0, 224.0, 255.0], p2 * 0.42);

                    // Luminous core disc
                    let core = 1.0 - smoothstep(0.18, 0.186, r);
                    let core_col = lerp_rgb([222.0, 246.0, 255.0], [56.0, 166.0, 226.0], (u + v) * 0.55);
                    c = lerp_rgb(c, core_col, core * 0.92);

                    // Fine geometric grid hairlines
                    let gx = ((u * 8.0).fract() - 0.5).abs();
                    let gy = ((v * 8.0).fract() - 0.5).abs();
                    let grid = (1.0 - smoothstep(0.0, 0.018, gx)).max(1.0 - smoothstep(0.0, 0.018, gy));
                    c = lerp_rgb(c, [190.0, 235.0, 255.0], grid * 0.10);
                    c
                }
                CoverTheme::PaperGold => {
                    // Deep charcoal-crimson lacquer with burnished gold concentric arcs
                    let bg = lerp_rgb([34.0, 14.0, 18.0], [18.0, 14.0, 20.0], r * 1.4);
                    let mut c = bg;

                    let glow = (-r * 2.5).exp();
                    c = lerp_rgb(c, [196.0, 62.0, 48.0], glow * 0.55);

                    // Offset warm gold moon
                    let mdx = u - 0.46;
                    let mdy = v - 0.46;
                    let mr = (mdx * mdx + mdy * mdy).sqrt();
                    let moon = 1.0 - smoothstep(0.24, 0.246, mr);
                    let moon_col = lerp_rgb([246.0, 204.0, 114.0], [208.0, 134.0, 48.0], (u + v) * 0.65);
                    c = lerp_rgb(c, moon_col, moon);

                    // Dark eclipse crescent cut
                    let edx = u - 0.57;
                    let edy = v - 0.39;
                    let er = (edx * edx + edy * edy).sqrt();
                    let eclipse = 1.0 - smoothstep(0.185, 0.191, er);
                    c = lerp_rgb(c, [26.0, 14.0, 18.0], eclipse * 0.94);

                    // Gold hairline ring
                    let ring = 1.0 - smoothstep(0.0025, 0.006, (r - 0.36).abs());
                    c = lerp_rgb(c, [248.0, 214.0, 132.0], ring * 0.68);
                    c
                }
                CoverTheme::AnalogDrift => {
                    // Deep violet-indigo with electric magenta-lavender orb and scan wave
                    let bg = lerp_rgb([20.0, 14.0, 38.0], [48.0, 18.0, 66.0], v);
                    let mut c = bg;

                    let orb = 1.0 - smoothstep(0.21, 0.218, r);
                    let orb_col = lerp_rgb([244.0, 108.0, 184.0], [136.0, 84.0, 246.0], v * 1.2);
                    c = lerp_rgb(c, orb_col, orb);

                    let halo = (-((r - 0.24).abs()) * 14.0).exp();
                    c = lerp_rgb(c, [232.0, 122.0, 210.0], halo * 0.35);

                    // Sine wave ribbon across middle
                    let wave_y = 0.56 + 0.08 * (u * std::f32::consts::TAU * 2.0).sin();
                    let wave = 1.0 - smoothstep(0.004, 0.012, (v - wave_y).abs());
                    c = lerp_rgb(c, [255.0, 226.0, 248.0], wave * 0.72);
                    c
                }
                CoverTheme::Botanical => {
                    // Warm cream paper with deep forest emerald and sage overlapping botanical arcs
                    let bg = lerp_rgb([238.0, 234.0, 222.0], [222.0, 218.0, 204.0], v);
                    let mut c = bg;

                    // Large deep teal-emerald circle
                    let c1 = ((u - 0.38).powi(2) + (v - 0.56).powi(2)).sqrt();
                    let m1 = 1.0 - smoothstep(0.29, 0.296, c1);
                    c = lerp_rgb(c, [22.0, 96.0, 78.0], m1 * 0.92);

                    // Overlapping sage circle
                    let c2 = ((u - 0.64).powi(2) + (v - 0.40).powi(2)).sqrt();
                    let m2 = 1.0 - smoothstep(0.24, 0.246, c2);
                    c = lerp_rgb(c, [66.0, 146.0, 112.0], m2 * 0.78);

                    // Warm terracotta seed dot
                    let c3 = ((u - 0.60).powi(2) + (v - 0.66).powi(2)).sqrt();
                    let m3 = 1.0 - smoothstep(0.075, 0.080, c3);
                    c = lerp_rgb(c, [206.0, 102.0, 62.0], m3 * 0.95);

                    // Fine dark botanical ring
                    let ring = 1.0 - smoothstep(0.002, 0.005, (r - 0.39).abs());
                    c = lerp_rgb(c, [26.0, 56.0, 48.0], ring * 0.45);
                    c
                }
                CoverTheme::Magnetic => {
                    let bg = lerp_rgb([18.0, 28.0, 34.0], [28.0, 54.0, 64.0], u);
                    let mut c = bg;
                    let stripes = ((angle * 6.0 + r * 14.0).sin() * 0.5 + 0.5).powf(4.0);
                    c = lerp_rgb(c, [84.0, 186.0, 194.0], stripes * 0.35);
                    let center = 1.0 - smoothstep(0.19, 0.196, r);
                    c = lerp_rgb(c, [224.0, 238.0, 240.0], center * 0.88);
                    c
                }
                CoverTheme::Velvet => {
                    let bg = lerp_rgb([26.0, 18.0, 42.0], [68.0, 26.0, 54.0], (u + v) * 0.5);
                    let mut c = bg;
                    let w1 = smoothstep(0.45, 0.46, v + 0.09 * (u * 5.0).sin());
                    c = lerp_rgb(c, [218.0, 96.0, 114.0], w1 * 0.52);
                    let w2 = smoothstep(0.64, 0.65, v - 0.06 * (u * 6.0).cos());
                    c = lerp_rgb(c, [24.0, 16.0, 36.0], w2 * 0.72);
                    c
                }
            };

            // Subtle vinyl/paper micro-grain + vignette for authentic sleeve texture
            let grain = hash_noise(x, y) * 6.5;
            let vig = 1.0 - smoothstep(0.45, 0.82, r) * 0.18;
            col[0] = (col[0] * vig + grain).clamp(0.0, 255.0);
            col[1] = (col[1] * vig + grain).clamp(0.0, 255.0);
            col[2] = (col[2] * vig + grain).clamp(0.0, 255.0);

            let idx = ((y * size + x) * 4) as usize;
            rgba[idx] = col[0] as u8;
            rgba[idx + 1] = col[1] as u8;
            rgba[idx + 2] = col[2] as u8;
            rgba[idx + 3] = 255;
        }
    }
    rgba
}

fn rgba_to_slint_image(rgba: &[u8], size: u32) -> Image {
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(size, size);
    buf.make_mut_bytes().copy_from_slice(rgba);
    Image::from_rgba8(buf)
}

fn load_svg_image(path: &Path) -> Option<Image> {
    let bytes = std::fs::read(path).ok()?;
    Image::load_from_svg_data(&bytes).ok()
}

fn apply_accent(win: &MainWindow, palette: AccentPalette) {
    let rgb = if win.get_dark_theme() {
        palette.dark
    } else {
        palette.light
    };
    win.set_accent(Color::from_rgb_u8(rgb.r, rgb.g, rgb.b));
}

fn apply_skin(win: &MainWindow, skins: &[DiscSkin], selected_id: Option<&str>) {
    let is_jewel = selected_id
        .map(|id| id.eq_ignore_ascii_case(JEWEL_CASE_SKIN_ID))
        .unwrap_or(false);
    let resolved = if is_jewel {
        None
    } else {
        selected_id.and_then(|id| find_skin_by_id(skins, id))
    };

    if is_jewel {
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

struct ShotAssets {
    skins: Vec<DiscSkin>,
    solstice_img: Image,
    solstice_pal: AccentPalette,
    cobalt_img: Image,
    cobalt_pal: AccentPalette,
    paper_img: Image,
    paper_pal: AccentPalette,
    analog_img: Image,
    analog_pal: AccentPalette,
    botanical_img: Image,
    botanical_pal: AccentPalette,
    magnetic_img: Image,
    velvet_img: Image,
}

fn build_assets(root: &Path) -> ShotAssets {
    let skins = discover_skins_from_dirs(&[root.join("skins")]);

    let make = |theme: CoverTheme, sz: u32| -> (Image, AccentPalette) {
        let rgba = generate_cover_rgba(theme, sz);
        let pal = pick_from_rgba(&rgba);
        (rgba_to_slint_image(&rgba, sz), pal)
    };

    let (solstice_img, solstice_pal) = make(CoverTheme::Solstice, 384);
    let (cobalt_img, cobalt_pal) = make(CoverTheme::Cobalt, 384);
    let (paper_img, paper_pal) = make(CoverTheme::PaperGold, 384);
    let (analog_img, analog_pal) = make(CoverTheme::AnalogDrift, 384);
    let (botanical_img, botanical_pal) = make(CoverTheme::Botanical, 384);
    let (magnetic_img, _) = make(CoverTheme::Magnetic, 128);
    let (velvet_img, _) = make(CoverTheme::Velvet, 128);

    ShotAssets {
        skins,
        solstice_img,
        solstice_pal,
        cobalt_img,
        cobalt_pal,
        paper_img,
        paper_pal,
        analog_img,
        analog_pal,
        botanical_img,
        botanical_pal,
        magnetic_img,
        velvet_img,
    }
}

fn reset_common(win: &MainWindow) {
    win.set_settings_open(false);
    win.set_about_open(false);
    win.set_menu_open(false);
    win.set_filter_open(false);
    win.set_save_playlist_open(false);
    win.set_radio_on_air(false);
    win.set_exclusive_refused(false);
    win.set_has_disc_blur(false);
    win.set_disc_blur_live(false);
    win.set_search_query(SharedString::new());
    win.set_hover_info_text(SharedString::new());
    win.set_status_notice_text(SharedString::new());
    win.set_favorites_count_text(SharedString::from("14"));
    win.set_playing(true);
    win.set_muted(false);
    win.set_shuffle(false);
    win.set_repeat_mode(1);
    win.set_volume_bar_fraction(0.78);
    win.set_volume_icon_state(2);
    win.set_volume_text(SharedString::from("78%"));
    win.set_volume_is_bit_perfect(false);
    win.set_spin_enabled(true);
    win.set_spin_speed_rpm(45);
    win.set_exclusive_mode(true);
}

fn configure_shot(win: &MainWindow, assets: &ShotAssets, idx: usize) -> (&'static str, f32, f32) {
    reset_common(win);

    match idx {
        // 1. Hero: Dark theme, Queue view, Full Disc spinning cover art
        0 => {
            win.set_dark_theme(true);
            win.set_queue_open(true);
            win.set_view_mode(0);
            win.set_panel_header_title(SharedString::from("Queue"));
            win.set_view_count_text(SharedString::new());

            apply_skin(win, &assets.skins, None);
            win.set_has_cover(true);
            win.set_cover_image(assets.solstice_img.clone());
            win.set_disc_angle(28.0);
            apply_accent(win, assets.solstice_pal);

            win.set_track_title(SharedString::from("Amber Horizon"));
            win.set_track_artist(SharedString::from("Kestrel & Loom"));
            win.set_elapsed_text(SharedString::from("1:54"));
            win.set_total_text(SharedString::from("4:18"));
            win.set_duration_seconds(258.0);
            win.set_progress(114.0 / 258.0);
            win.set_volume_bar_fraction(1.0);
            win.set_volume_text(SharedString::from("100%"));
            win.set_volume_is_bit_perfect(true);

            win.set_is_hi_res(true);
            win.set_format_name(SharedString::from("FLAC"));
            win.set_format_details_and_device(SharedString::from(
                "24-bit / 96 kHz  ·  USB DAC",
            ));
            win.set_queue_runtime_text(SharedString::from("8 tracks  ·  37:55"));
            win.set_queue_runtime_compact(SharedString::from("37:55"));

            let rows = vec![
                QueueTrackItem { row_index: 0, track_id: "t1".into(), index_label: "01".into(), title: "Morning Oscillator".into(), artist: "Kestrel & Loom".into(), duration: "3:42".into(), active: false, dimmed: true, favorite: false, queue_index: 0 },
                QueueTrackItem { row_index: 1, track_id: "t2".into(), index_label: "02".into(), title: "Amber Horizon".into(), artist: "Kestrel & Loom".into(), duration: "4:18".into(), active: true, dimmed: false, favorite: true, queue_index: 1 },
                QueueTrackItem { row_index: 2, track_id: "t3".into(), index_label: "03".into(), title: "Glass Meridian".into(), artist: "Kestrel & Loom".into(), duration: "5:06".into(), active: false, dimmed: false, favorite: false, queue_index: 2 },
                QueueTrackItem { row_index: 3, track_id: "t4".into(), index_label: "04".into(), title: "Still Water Tape".into(), artist: "Kestrel & Loom".into(), duration: "3:51".into(), active: false, dimmed: false, favorite: true, queue_index: 3 },
                QueueTrackItem { row_index: 4, track_id: "t5".into(), index_label: "05".into(), title: "Low Tide Harmonics".into(), artist: "Kestrel & Loom".into(), duration: "4:44".into(), active: false, dimmed: false, favorite: false, queue_index: 4 },
                QueueTrackItem { row_index: 5, track_id: "t6".into(), index_label: "06".into(), title: "Copper Lantern".into(), artist: "Kestrel & Loom".into(), duration: "6:12".into(), active: false, dimmed: false, favorite: false, queue_index: 5 },
                QueueTrackItem { row_index: 6, track_id: "t7".into(), index_label: "07".into(), title: "Night Ferry".into(), artist: "Kestrel & Loom".into(), duration: "4:29".into(), active: false, dimmed: false, favorite: true, queue_index: 6 },
                QueueTrackItem { row_index: 7, track_id: "t8".into(), index_label: "08".into(), title: "First Light".into(), artist: "Kestrel & Loom".into(), duration: "5:33".into(), active: false, dimmed: false, favorite: false, queue_index: 7 },
            ];
            win.set_queue_total_rows(rows.len() as i32);
            win.set_queue_tracks(ModelRc::new(VecModel::from(rows)));

            ("player-dark-queue.png", 560.0, 382.0)
        }

        // 2. Dark theme, Albums view + CNC Aluminium CD player skin
        1 => {
            win.set_dark_theme(true);
            win.set_queue_open(true);
            win.set_view_mode(1);
            win.set_panel_header_title(SharedString::from("Albums"));
            win.set_view_count_text(SharedString::from("7"));
            win.set_selected_album_id(SharedString::new());

            apply_skin(win, &assets.skins, Some("cd-cnc-aluminium"));
            win.set_has_cover(true);
            win.set_cover_image(assets.cobalt_img.clone());
            win.set_disc_angle(112.0);
            apply_accent(win, assets.cobalt_pal);

            win.set_track_title(SharedString::from("North Pier Nocturne"));
            win.set_track_artist(SharedString::from("Maren Solberg Quartet"));
            win.set_elapsed_text(SharedString::from("2:41"));
            win.set_total_text(SharedString::from("5:22"));
            win.set_duration_seconds(322.0);
            win.set_progress(161.0 / 322.0);

            win.set_is_hi_res(true);
            win.set_format_name(SharedString::from("FLAC"));
            win.set_format_details_and_device(SharedString::from(
                "24-bit / 192 kHz  ·  Studio USB DAC",
            ));
            win.set_queue_runtime_text(SharedString::from("9 tracks  ·  44:12"));
            win.set_queue_runtime_compact(SharedString::from("44:12"));

            let albums = vec![
                AlbumListItem { row_index: 0, album_id: "a1".into(), title: "Cobalt Reflections".into(), subtitle: "Maren Solberg Quartet · 9 tracks".into(), has_cover: true, cover: assets.cobalt_img.clone(), is_header: false },
                AlbumListItem { row_index: 1, album_id: "a2".into(), title: "Solstice Telemetry".into(), subtitle: "Kestrel & Loom · 8 tracks".into(), has_cover: true, cover: assets.solstice_img.clone(), is_header: false },
                AlbumListItem { row_index: 2, album_id: "a3".into(), title: "Paper Lanterns".into(), subtitle: "Nora Vance · 10 tracks".into(), has_cover: true, cover: assets.paper_img.clone(), is_header: false },
                AlbumListItem { row_index: 3, album_id: "a4".into(), title: "Analog Drift".into(), subtitle: "Vektor Field · 7 tracks".into(), has_cover: true, cover: assets.analog_img.clone(), is_header: false },
                AlbumListItem { row_index: 4, album_id: "a5".into(), title: "Botanical Studies".into(), subtitle: "Hana Sato Trio · 11 tracks".into(), has_cover: true, cover: assets.botanical_img.clone(), is_header: false },
                AlbumListItem { row_index: 5, album_id: "a6".into(), title: "Magnetic North".into(), subtitle: "Soren Lind · 8 tracks".into(), has_cover: true, cover: assets.magnetic_img.clone(), is_header: false },
                AlbumListItem { row_index: 6, album_id: "a7".into(), title: "Velvet Static".into(), subtitle: "The Glass Harbour · 9 tracks".into(), has_cover: true, cover: assets.velvet_img.clone(), is_header: false },
            ];
            win.set_albums_total_rows(albums.len() as i32);
            win.set_albums_list(ModelRc::new(VecModel::from(albums)));

            ("player-dark-albums-skin.png", 560.0, 382.0)
        }

        // 3. Light theme, Hybrid Offline Radio builder + Jewel Case visual
        2 => {
            win.set_dark_theme(false);
            win.set_queue_open(true);
            win.set_view_mode(5);
            win.set_radio_on_air(false);
            win.set_panel_header_title(SharedString::from("Radio"));
            win.set_view_count_text(SharedString::new());

            apply_skin(win, &assets.skins, Some(JEWEL_CASE_SKIN_ID));
            win.set_has_cover(true);
            win.set_cover_image(assets.botanical_img.clone());
            apply_accent(win, assets.botanical_pal);

            win.set_track_title(SharedString::from("Cedar & Rain"));
            win.set_track_artist(SharedString::from("Hana Sato Trio"));
            win.set_elapsed_text(SharedString::from("1:18"));
            win.set_total_text(SharedString::from("3:54"));
            win.set_duration_seconds(234.0);
            win.set_progress(78.0 / 234.0);

            win.set_is_hi_res(true);
            win.set_format_name(SharedString::from("ALAC"));
            win.set_format_details_and_device(SharedString::from(
                "24-bit / 88.2 kHz  ·  Studio USB DAC",
            ));
            win.set_queue_runtime_text(SharedString::from("11 tracks  ·  41:08"));
            win.set_queue_runtime_compact(SharedString::from("41:08"));

            let tokens = vec![
                RadioToken::new(RadioTokenKind::Genre, "Jazz", false),
                RadioToken::new(RadioTokenKind::Year, "2020s", false),
                RadioToken::new(RadioTokenKind::Genre, "Metal", true),
            ];
            let chips: Vec<RadioChipItem> = tokens
                .iter()
                .map(|t| RadioChipItem {
                    kind_label: SharedString::from(t.kind.short_label()),
                    label: SharedString::from(t.display_label()),
                    excluded: t.excluded,
                })
                .collect();
            win.set_radio_chips(ModelRc::new(VecModel::from(chips)));
            win.set_radio_hires_only(true);
            win.set_radio_favorites_only(false);
            win.set_radio_prefer_favorites(true);
            win.set_radio_match_count(42);
            win.set_radio_has_filters(true);
            win.set_radio_stations_tab(0);

            let stations = vec![
                SavedStationItem {
                    name: "Late Night Hi-Res".into(),
                    description: "Jazz · 2020s · Hi-Res · Prefer ♥".into(),
                },
                SavedStationItem {
                    name: "Acoustic Focus".into(),
                    description: "Chamber, Folk · Lossless".into(),
                },
            ];
            win.set_saved_stations(ModelRc::new(VecModel::from(stations)));
            win.set_recent_stations(ModelRc::new(VecModel::from(vec![
                RecentStationItem {
                    index: 0,
                    description: "Ambient · 24-bit · 28 tracks".into(),
                },
                RecentStationItem {
                    index: 1,
                    description: "Jazz, Classical · Favorites".into(),
                },
            ])));

            ("player-light-radio-jewel.png", 560.0, 382.0)
        }

        // 4. Dark theme, 10-band Equalizer overlay + Graphite Square skin
        3 => {
            win.set_dark_theme(true);
            win.set_queue_open(true);
            win.set_view_mode(0);
            win.set_panel_header_title(SharedString::from("Queue"));

            apply_skin(win, &assets.skins, Some("cd-graphite-square"));
            win.set_has_cover(true);
            win.set_cover_image(assets.analog_img.clone());
            win.set_disc_angle(64.0);
            apply_accent(win, assets.analog_pal);

            win.set_track_title(SharedString::from("Tape Loop 04"));
            win.set_track_artist(SharedString::from("Vektor Field"));
            win.set_elapsed_text(SharedString::from("3:12"));
            win.set_total_text(SharedString::from("5:48"));
            win.set_duration_seconds(348.0);
            win.set_progress(192.0 / 348.0);
            win.set_is_hi_res(true);
            win.set_format_name(SharedString::from("FLAC"));
            win.set_format_details_and_device(SharedString::from(
                "24-bit / 96 kHz  ·  USB DAC",
            ));
            win.set_queue_runtime_text(SharedString::from("7 tracks  ·  36:20"));

            let eq_rows = vec![
                QueueTrackItem { row_index: 0, track_id: "e1".into(), index_label: "01".into(), title: "Signal Floor".into(), artist: "Vektor Field".into(), duration: "4:12".into(), active: false, dimmed: true, favorite: false, queue_index: 0 },
                QueueTrackItem { row_index: 1, track_id: "e2".into(), index_label: "02".into(), title: "Tape Loop 04".into(), artist: "Vektor Field".into(), duration: "5:48".into(), active: true, dimmed: false, favorite: true, queue_index: 1 },
                QueueTrackItem { row_index: 2, track_id: "e3".into(), index_label: "03".into(), title: "Phase Shifter".into(), artist: "Vektor Field".into(), duration: "4:55".into(), active: false, dimmed: false, favorite: false, queue_index: 2 },
                QueueTrackItem { row_index: 3, track_id: "e4".into(), index_label: "04".into(), title: "Oxide Drift".into(), artist: "Vektor Field".into(), duration: "5:18".into(), active: false, dimmed: false, favorite: true, queue_index: 3 },
                QueueTrackItem { row_index: 4, track_id: "e5".into(), index_label: "05".into(), title: "Subharmonic".into(), artist: "Vektor Field".into(), duration: "6:04".into(), active: false, dimmed: false, favorite: false, queue_index: 4 },
                QueueTrackItem { row_index: 5, track_id: "e6".into(), index_label: "06".into(), title: "Cathode Glow".into(), artist: "Vektor Field".into(), duration: "4:41".into(), active: false, dimmed: false, favorite: true, queue_index: 5 },
                QueueTrackItem { row_index: 6, track_id: "e7".into(), index_label: "07".into(), title: "Carrier Wave".into(), artist: "Vektor Field".into(), duration: "5:22".into(), active: false, dimmed: false, favorite: false, queue_index: 6 },
            ];
            win.set_queue_total_rows(eq_rows.len() as i32);
            win.set_queue_tracks(ModelRc::new(VecModel::from(eq_rows)));

            win.set_settings_open(true);
            win.set_settings_tab(3); // Equalizer
            win.set_eq_enabled(true);
            win.set_eq_preset_label(SharedString::from("Warm Studio"));
            win.set_eq_headroom_text(SharedString::from("-4.5 dB headroom"));

            let gains: [f32; 10] = [4.5, 3.5, 1.5, -1.0, -2.0, -0.5, 1.5, 3.0, 4.0, 2.5];
            let bands: Vec<EqBandItem> = BAND_LABELS
                .iter()
                .zip(gains.iter())
                .map(|(lbl, &g)| EqBandItem {
                    label: SharedString::from(*lbl),
                    gain_db: g,
                })
                .collect();
            win.set_eq_bands(ModelRc::new(VecModel::from(bands)));

            ("player-dark-equalizer.png", 560.0, 382.0)
        }

        // 5. Compact mini-player mode + Titanium & Brass CD player skin
        _ => {
            win.set_dark_theme(true);
            win.set_queue_open(false);
            win.set_view_mode(0);

            apply_skin(win, &assets.skins, Some("cd-titanium-brass"));
            win.set_has_cover(true);
            win.set_cover_image(assets.paper_img.clone());
            win.set_disc_angle(42.0);
            apply_accent(win, assets.paper_pal);

            win.set_track_title(SharedString::from("Paper Lanterns"));
            win.set_track_artist(SharedString::from("Nora Vance"));
            win.set_elapsed_text(SharedString::from("2:05"));
            win.set_total_text(SharedString::from("4:10"));
            win.set_duration_seconds(250.0);
            win.set_progress(0.5);
            win.set_volume_bar_fraction(1.0);
            win.set_volume_text(SharedString::from("100%"));
            win.set_volume_is_bit_perfect(true);

            win.set_is_hi_res(true);
            win.set_format_name(SharedString::from("FLAC"));
            win.set_format_details_and_device(SharedString::from(
                "24-bit / 96 kHz  ·  USB DAC",
            ));
            win.set_queue_runtime_text(SharedString::from("10 tracks  ·  42:15"));
            win.set_queue_runtime_compact(SharedString::from("42:15"));

            ("player-compact-skin.png", 264.0, 382.0)
        }
    }
}

fn main() {
    slint::BackendSelector::new()
        .renderer_name("skia".into())
        .select()
        .expect("failed to select Skia renderer");

    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let out_dir: PathBuf = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("docs/screenshots"));
    std::fs::create_dir_all(&out_dir).expect("failed to create output directory");

    let assets = Rc::new(build_assets(&root));
    let win = MainWindow::new().expect("failed to create MainWindow");
    win.window().set_size(LogicalSize::new(560.0, 382.0));
    win.show().expect("failed to show window");

    let total_shots = 5usize;
    let step = Rc::new(RefCell::new(0usize));
    let phase_capture = Rc::new(RefCell::new(false));
    let pending_name = Rc::new(RefCell::new(String::new()));

    let timer = Timer::default();
    let win_weak = win.as_weak();
    let assets_c = assets.clone();
    let out_dir_c = out_dir.clone();

    timer.start(slint::TimerMode::Repeated, Duration::from_millis(160), move || {
        let Some(win) = win_weak.upgrade() else {
            let _ = slint::quit_event_loop();
            return;
        };

        let mut capturing = phase_capture.borrow_mut();
        let mut idx = step.borrow_mut();

        if !*capturing {
            if *idx >= total_shots {
                let _ = slint::quit_event_loop();
                return;
            }
            let (filename, w, h) = configure_shot(&win, &assets_c, *idx);
            win.window().set_size(LogicalSize::new(w, h));
            win.window().request_redraw();
            *pending_name.borrow_mut() = filename.to_string();
            *capturing = true;
        } else {
            let filename = pending_name.borrow().clone();
            match win.window().take_snapshot() {
                Ok(buf) => {
                    let (w, h) = (buf.width(), buf.height());
                    let img = image::RgbaImage::from_raw(w, h, buf.as_bytes().to_vec())
                        .expect("snapshot buffer size mismatch");
                    let dest = out_dir_c.join(&filename);
                    img.save(&dest).expect("failed to save screenshot PNG");
                    println!("Saved {} ({w}x{h})", dest.display());
                }
                Err(e) => {
                    eprintln!("Failed to snapshot {filename}: {e}");
                }
            }
            *capturing = false;
            *idx += 1;
        }
    });

    slint::run_event_loop().expect("event loop failed");
}
