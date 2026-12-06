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
}
