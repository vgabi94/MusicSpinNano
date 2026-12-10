use std::path::{Path, PathBuf};

use image::imageops::FilterType;
use image::{DynamicImage, GenericImageView};
use lofty::file::TaggedFileExt;
use lofty::picture::PictureType;
use lofty::probe::Probe;
use serde::{Deserialize, Serialize};

use crate::accent::{self, AccentPalette};
use crate::Result;

pub const COVER_CACHE_SIZE: u32 = 256;
pub const THUMB_CACHE_SIZE: u32 = 72;
pub const DISC_BLUR_SIZE: u32 = 160;
pub const MOTION_BLUR_MIN_RPM: f64 = 60.0;
pub const MOTION_BLUR_MAX_ARC_DEG: f64 = 120.0;

const FOLDER_COVER_NAMES: &[&str] = &[
    "cover", "folder", "front", "album", "artwork", "albumart", "disc",
];
const COVER_EXTENSIONS: &[&str] = &["jpg", "jpeg", "png", "webp", "bmp"];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolvedCover {
    pub cache_path: PathBuf,
    pub accent: AccentPalette,
}

#[derive(Debug, Clone)]
pub struct DecodedCover {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub accent: AccentPalette,
    pub cache_path: PathBuf,
}

#[derive(Debug, Clone)]
pub struct DecodedThumb {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub cache_path: PathBuf,
}

pub fn extract_cover_bytes(track_path: &Path) -> Option<Vec<u8>> {
    if let Some(embedded) = extract_embedded_picture(track_path) {
        return Some(embedded);
    }
    find_folder_cover(track_path).and_then(|p| std::fs::read(p).ok())
}

fn extract_embedded_picture(track_path: &Path) -> Option<Vec<u8>> {
    let tagged = Probe::open(track_path)
        .ok()?
        .guess_file_type()
        .ok()?
        .read()
        .ok()?;

    let mut fallback: Option<&[u8]> = None;
    for tag in tagged.tags() {
        for pic in tag.pictures() {
            if pic.data().is_empty() {
                continue;
            }
            if pic.pic_type() == PictureType::CoverFront {
                return Some(pic.data().to_vec());
            }
            if fallback.is_none() {
                fallback = Some(pic.data());
            }
        }
    }
    fallback.map(|bytes| bytes.to_vec())
}

pub fn find_folder_cover(track_path: &Path) -> Option<PathBuf> {
    let dir = track_path.parent()?;
    let entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_file())
        .collect();

    for preferred in FOLDER_COVER_NAMES {
        for path in &entries {
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .map(|s| s.to_ascii_lowercase());
            let ext = path
                .extension()
                .and_then(|s| s.to_str())
                .map(|s| s.to_ascii_lowercase());
            if stem.as_deref() == Some(*preferred)
                && ext
                    .as_deref()
                    .is_some_and(|e| COVER_EXTENSIONS.contains(&e))
            {
                return Some(path.clone());
            }
        }
    }
    None
}

pub fn load_or_cache_cover(
    covers_dir: &Path,
    album_key: &str,
    track_path: &Path,
) -> Result<Option<DecodedCover>> {
    let cache_path = covers_dir.join(format!("{}.png", fnv1a_hex(album_key)));

    if cache_path.exists() {
        if let Ok(img) = image::open(&cache_path) {
            return Ok(Some(decoded_from_image(img, cache_path)));
        }
    }

    let Some(bytes) = extract_cover_bytes(track_path) else {
        return Ok(None);
    };
    let Ok(img) = image::load_from_memory(&bytes) else {
        return Ok(None);
    };

    let square = crop_and_resize_square(&img, COVER_CACHE_SIZE);
    std::fs::create_dir_all(covers_dir)?;
    let _ = square.save(&cache_path);

    Ok(Some(decoded_from_image(square, cache_path)))
}

/// Fast low-resolution (72x72) thumbnail loader for album lists.
/// Skips accent extraction and caches a dedicated `<hash>_72.png` so list rendering stays instant.
pub fn load_or_cache_thumb(
    covers_dir: &Path,
    album_key: &str,
    track_path: &Path,
) -> Result<Option<DecodedThumb>> {
    let hash = fnv1a_hex(album_key);
    let thumb_path = covers_dir.join(format!("{hash}_{THUMB_CACHE_SIZE}.png"));

    if thumb_path.exists() {
        if let Ok(img) = image::open(&thumb_path) {
            return Ok(Some(thumb_from_image(img, thumb_path)));
        }
    }

    // Reuse existing 256x256 full cover cache if present instead of re-reading the audio file
    let full_path = covers_dir.join(format!("{hash}.png"));
    let src_img = if full_path.exists() {
        image::open(&full_path).ok()
    } else {
        None
    };

    let img = match src_img {
        Some(i) => i,
        None => {
            let Some(bytes) = extract_cover_bytes(track_path) else {
                return Ok(None);
            };
            let Ok(i) = image::load_from_memory(&bytes) else {
                return Ok(None);
            };
            i
        }
    };

    let thumb = crop_and_resize_square(&img, THUMB_CACHE_SIZE);
    std::fs::create_dir_all(covers_dir)?;
    let _ = thumb.save(&thumb_path);
    Ok(Some(thumb_from_image(thumb, thumb_path)))
}

fn thumb_from_image(img: DynamicImage, cache_path: PathBuf) -> DecodedThumb {
    let rgba_img = img.to_rgba8();
    let (width, height) = rgba_img.dimensions();
    DecodedThumb {
        width,
        height,
        rgba: rgba_img.into_raw(),
        cache_path,
    }
}

fn decoded_from_image(img: DynamicImage, cache_path: PathBuf) -> DecodedCover {
    let rgba_img = img.to_rgba8();
    let (width, height) = rgba_img.dimensions();
    let rgba = rgba_img.into_raw();
    let accent = accent::pick_from_rgba(&rgba);
    DecodedCover {
        width,
        height,
        rgba,
        accent,
        cache_path,
    }
}

fn crop_and_resize_square(img: &DynamicImage, size: u32) -> DynamicImage {
    let (w, h) = img.dimensions();
    let side = w.min(h);
    let x = (w - side) / 2;
    let y = (h - side) / 2;
    let cropped = img.crop_imm(x, y, side, side);
    if side == size {
        cropped
    } else {
        cropped.resize_exact(size, size, FilterType::Triangle)
    }
}

fn fnv1a_hex(input: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in input.as_bytes() {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}")
}

pub fn decode_rgba_bytes(bytes: &[u8]) -> Option<(Vec<u8>, u32, u32)> {
    let img = image::load_from_memory(bytes).ok()?;
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    Some((rgba.into_raw(), w, h))
}

/// Returns the angular shutter arc in degrees for precomputed rotational motion blur at `rpm`.
/// Returns `0.0` at or below 60 RPM so slower speeds remain razor sharp, then ramps smoothly
/// up to 120 degrees at 500 RPM.
pub fn rotational_blur_arc_deg(rpm: f64) -> f64 {
    if !rpm.is_finite() || rpm <= MOTION_BLUR_MIN_RPM {
        return 0.0;
    }
    let t = ((rpm - MOTION_BLUR_MIN_RPM) / (500.0 - MOTION_BLUR_MIN_RPM)).clamp(0.0, 1.0);
    t * MOTION_BLUR_MAX_ARC_DEG
}

/// Quantizes `rpm` into 5 RPM cache buckets for rotational motion blur, or `None` when no blur applies.
pub fn blur_rpm_bucket(rpm: f64) -> Option<u32> {
    if rotational_blur_arc_deg(rpm) <= 0.0 {
        return None;
    }
    let bucket = ((rpm.clamp(MOTION_BLUR_MIN_RPM + 1.0, 500.0) / 5.0).round() as u32) * 5;
    Some(bucket.clamp(65, 500))
}

/// Precomputes a rotationally motion-blurred circular disc RGBA image for `rpm`.
/// Uses an exact 2-pass rotational comb+box filter (15 × 11 = 165 effective uniform angular samples
/// in just 26 taps/pixel) so even 500 RPM produces a smooth photographic CD swirl with zero
/// per-frame CPU overhead during 60 FPS playback.
pub fn build_rotational_blur_rgba(
    src_rgba: &[u8],
    src_w: u32,
    src_h: u32,
    rpm: f64,
) -> Option<(Vec<u8>, u32, u32)> {
    let arc_deg = rotational_blur_arc_deg(rpm);
    if arc_deg <= 0.0 || src_w == 0 || src_h == 0 {
        return None;
    }
    let expected = (src_w as usize).checked_mul(src_h as usize)?.checked_mul(4)?;
    if src_rgba.len() != expected {
        return None;
    }

    // Center-crop to square and downsample to DISC_BLUR_SIZE for fast, memory-light precomputation.
    let target = src_w.min(src_h).min(DISC_BLUR_SIZE).max(2);
    let square = if src_w == target && src_h == target {
        src_rgba.to_vec()
    } else {
        let buf = image::RgbaImage::from_raw(src_w, src_h, src_rgba.to_vec())?;
        let side = src_w.min(src_h);
        let x0 = (src_w - side) / 2;
        let y0 = (src_h - side) / 2;
        let cropped = image::imageops::crop_imm(&buf, x0, y0, side, side).to_image();
        image::imageops::resize(&cropped, target, target, FilterType::Triangle).into_raw()
    };

    let size = target as usize;
    let arc_rad = arc_deg.to_radians() as f32;

    let out = if arc_deg <= 24.0 {
        let k = 13usize;
        let delta = arc_rad / (k as f32);
        let angles: Vec<f32> = (0..k)
            .map(|i| (i as f32 - (k as f32 - 1.0) * 0.5) * delta)
            .collect();
        rotational_blur_pass(&square, size, &angles)
    } else {
        let k1 = 15usize;
        let k2 = 11usize;
        let delta = arc_rad / (k1 as f32);
        let sub_delta = delta / (k2 as f32);
        let angles1: Vec<f32> = (0..k1)
            .map(|i| (i as f32 - (k1 as f32 - 1.0) * 0.5) * delta)
            .collect();
        let angles2: Vec<f32> = (0..k2)
            .map(|j| (j as f32 - (k2 as f32 - 1.0) * 0.5) * sub_delta)
            .collect();
        let pass1 = rotational_blur_pass(&square, size, &angles1);
        rotational_blur_pass(&pass1, size, &angles2)
    };

    Some((out, target, target))
}

fn rotational_blur_pass(src: &[u8], size: usize, angles: &[f32]) -> Vec<u8> {
    let trig: Vec<(f32, f32)> = angles.iter().map(|&a| (a.cos(), a.sin())).collect();
    let half = (size as f32 - 1.0) * 0.5;
    let max_coord = (size - 1) as f32;
    let max_r2 = (half + 1.5) * (half + 1.5);
    let inv_n = 1.0 / (trig.len() as f32);

    let mut dst = src.to_vec();
    for y in 0..size {
        let dy = y as f32 - half;
        let dy2 = dy * dy;
        let row_off = y * size * 4;
        for x in 0..size {
            let dx = x as f32 - half;
            if dx * dx + dy2 > max_r2 {
                continue;
            }
            let mut ar = 0.0_f32;
            let mut ag = 0.0_f32;
            let mut ab = 0.0_f32;
            let mut aa = 0.0_f32;
            for &(c, s) in &trig {
                let sx = (half + dx * c - dy * s).clamp(0.0, max_coord);
                let sy = (half + dx * s + dy * c).clamp(0.0, max_coord);
                let x0 = sx.floor() as usize;
                let y0 = sy.floor() as usize;
                let x1 = (x0 + 1).min(size - 1);
                let y1 = (y0 + 1).min(size - 1);
                let fx = sx - x0 as f32;
                let fy = sy - y0 as f32;
                let w00 = (1.0 - fx) * (1.0 - fy);
                let w10 = fx * (1.0 - fy);
                let w01 = (1.0 - fx) * fy;
                let w11 = fx * fy;

                let i00 = (y0 * size + x0) * 4;
                let i10 = (y0 * size + x1) * 4;
                let i01 = (y1 * size + x0) * 4;
                let i11 = (y1 * size + x1) * 4;

                ar += src[i00] as f32 * w00
                    + src[i10] as f32 * w10
                    + src[i01] as f32 * w01
                    + src[i11] as f32 * w11;
                ag += src[i00 + 1] as f32 * w00
                    + src[i10 + 1] as f32 * w10
                    + src[i01 + 1] as f32 * w01
                    + src[i11 + 1] as f32 * w11;
                ab += src[i00 + 2] as f32 * w00
                    + src[i10 + 2] as f32 * w10
                    + src[i01 + 2] as f32 * w01
                    + src[i11 + 2] as f32 * w11;
                aa += src[i00 + 3] as f32 * w00
                    + src[i10 + 3] as f32 * w10
                    + src[i01 + 3] as f32 * w01
                    + src[i11 + 3] as f32 * w11;
            }
            let out_i = row_off + x * 4;
            dst[out_i] = (ar * inv_n).round().clamp(0.0, 255.0) as u8;
            dst[out_i + 1] = (ag * inv_n).round().clamp(0.0, 255.0) as u8;
            dst[out_i + 2] = (ab * inv_n).round().clamp(0.0, 255.0) as u8;
            dst[out_i + 3] = (aa * inv_n).round().clamp(0.0, 255.0) as u8;
        }
    }
    dst
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageBuffer, Rgba};

    #[test]
    fn caches_folder_cover_and_extracts_accent() {
        let tmp = tempfile::tempdir().unwrap();
        let album_dir = tmp.path().join("artist").join("album");
        let covers_dir = tmp.path().join("covers");
        std::fs::create_dir_all(&album_dir).unwrap();

        let cover_file = album_dir.join("cover.png");
        let img = ImageBuffer::from_pixel(64, 48, Rgba([20u8, 140, 220, 255]));
        img.save(&cover_file).unwrap();

        let fake_track = album_dir.join("01 - Track.flac");
        std::fs::write(&fake_track, b"").unwrap();

        let decoded = load_or_cache_cover(&covers_dir, "artist::album", &fake_track)
            .unwrap()
            .expect("should resolve folder cover");
        assert_eq!(decoded.width, COVER_CACHE_SIZE);
        assert_eq!(decoded.height, COVER_CACHE_SIZE);
        assert!(decoded.cache_path.exists());
        assert_ne!(decoded.accent.base, accent::DEFAULT_ACCENT);

        // Cache hit still works after original cover is removed
        std::fs::remove_file(&cover_file).unwrap();
        let cached = load_or_cache_cover(&covers_dir, "artist::album", &fake_track)
            .unwrap()
            .expect("should load from cache");
        assert_eq!(cached.width, COVER_CACHE_SIZE);
    }

    #[test]
    fn prefers_cover_over_disc_filename() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("album");
        std::fs::create_dir_all(&dir).unwrap();
        let disc = dir.join("disc.png");
        let cover = dir.join("cover.png");
        ImageBuffer::from_pixel(16, 16, Rgba([200u8, 10, 10, 255]))
            .save(&disc)
            .unwrap();
        ImageBuffer::from_pixel(16, 16, Rgba([10u8, 200, 10, 255]))
            .save(&cover)
            .unwrap();
        let track = dir.join("01.wav");
        std::fs::write(&track, b"").unwrap();
        assert_eq!(find_folder_cover(&track), Some(cover));
    }

    #[test]
    fn missing_or_corrupt_cover_returns_none_without_error() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("empty_album");
        let covers_dir = tmp.path().join("covers");
        std::fs::create_dir_all(&dir).unwrap();
        let track = dir.join("01.wav");
        std::fs::write(&track, b"").unwrap();

        assert!(load_or_cache_cover(&covers_dir, "empty::album", &track)
            .unwrap()
            .is_none());

        std::fs::write(dir.join("cover.png"), b"not-a-valid-png").unwrap();
        assert!(load_or_cache_cover(&covers_dir, "corrupt::album", &track)
            .unwrap()
            .is_none());
    }

    #[test]
    fn loads_and_caches_low_res_72px_thumbnail_independently() {
        let tmp = tempfile::tempdir().unwrap();
        let album_dir = tmp.path().join("alb");
        let covers_dir = tmp.path().join("covers");
        std::fs::create_dir_all(&album_dir).unwrap();

        let cover_file = album_dir.join("cover.png");
        ImageBuffer::from_pixel(300, 200, Rgba([230u8, 100, 60, 255]))
            .save(&cover_file)
            .unwrap();
        let fake_track = album_dir.join("01.flac");
        std::fs::write(&fake_track, b"").unwrap();

        let thumb = load_or_cache_thumb(&covers_dir, "a::b", &fake_track)
            .unwrap()
            .expect("should build 72px thumb");
        assert_eq!(thumb.width, THUMB_CACHE_SIZE);
        assert_eq!(thumb.height, THUMB_CACHE_SIZE);
        assert!(thumb.cache_path.exists());

        // Cached thumbnail works even after original cover is removed
        std::fs::remove_file(&cover_file).unwrap();
        let cached = load_or_cache_thumb(&covers_dir, "a::b", &fake_track)
            .unwrap()
            .expect("should hit thumb cache");
        assert_eq!(cached.width, THUMB_CACHE_SIZE);
    }

    #[test]
    fn rotational_motion_blur_preserves_solid_color_and_smooths_high_rpm_seams() {
        // Below or at 60 RPM: no blur applied
        assert_eq!(rotational_blur_arc_deg(1.0), 0.0);
        assert_eq!(rotational_blur_arc_deg(45.0), 0.0);
        assert_eq!(rotational_blur_arc_deg(60.0), 0.0);
        assert_eq!(rotational_blur_arc_deg(f64::NAN), 0.0);
        assert_eq!(blur_rpm_bucket(60.0), None);

        // Above 60 RPM: monotonically increases up to 120 deg at 500 RPM
        assert!(rotational_blur_arc_deg(100.0) > 0.0);
        assert!(rotational_blur_arc_deg(250.0) > rotational_blur_arc_deg(100.0));
        assert!((rotational_blur_arc_deg(500.0) - MOTION_BLUR_MAX_ARC_DEG).abs() < 1e-6);
        assert_eq!(blur_rpm_bucket(62.0), Some(65));
        assert_eq!(blur_rpm_bucket(500.0), Some(500));

        // 1. Solid-color disc preserves exact color inside the circle
        let sz = 64u32;
        let solid: Vec<u8> = [180u8, 90, 40, 255]
            .into_iter()
            .cycle()
            .take((sz * sz * 4) as usize)
            .collect();
        assert!(build_rotational_blur_rgba(&solid, sz, sz, 45.0).is_none());
        let (blurred_solid, bw, bh) = build_rotational_blur_rgba(&solid, sz, sz, 500.0).unwrap();
        assert_eq!((bw, bh), (sz, sz));
        let mid = ((sz / 2) * sz + (sz / 2)) as usize * 4;
        assert!((blurred_solid[mid] as i32 - 180).abs() <= 1);
        assert!((blurred_solid[mid + 1] as i32 - 90).abs() <= 1);
        assert!((blurred_solid[mid + 2] as i32 - 40).abs() <= 1);
        assert_eq!(blurred_solid[mid + 3], 255);

        // 2. Half-white / half-black disc produces smooth intermediate gray band at 500 RPM
        let mut split = vec![0u8; (sz * sz * 4) as usize];
        for y in 0..sz {
            for x in 0..sz {
                let i = (y * sz + x) as usize * 4;
                let v = if x < sz / 2 { 255 } else { 0 };
                split[i] = v;
                split[i + 1] = v;
                split[i + 2] = v;
                split[i + 3] = 255;
            }
        }
        let (blurred_split, _, _) = build_rotational_blur_rgba(&split, sz, sz, 500.0).unwrap();
        // Along the vertical seam near top/bottom of disc, pixels should blend to ~mid-gray
        let seam_px = ((sz / 4) * sz + (sz / 2)) as usize * 4;
        let seam_luma = blurred_split[seam_px];
        assert!(
            (80..=175).contains(&seam_luma),
            "expected smooth gray blend at 500 RPM seam, got {seam_luma}"
        );

        // 3. Oversized non-square source downscales cleanly to DISC_BLUR_SIZE × DISC_BLUR_SIZE
        let big = vec![128u8; (300 * 240 * 4) as usize];
        let (down, dw, dh) = build_rotational_blur_rgba(&big, 300, 240, 120.0).unwrap();
        assert_eq!((dw, dh), (DISC_BLUR_SIZE, DISC_BLUR_SIZE));
        assert_eq!(down.len(), (DISC_BLUR_SIZE * DISC_BLUR_SIZE * 4) as usize);
    }
}
