use std::path::Path;

use lofty::file::{AudioFile, FileType, TaggedFileExt};
use lofty::probe::Probe;
use lofty::tag::{Accessor, ItemKey};

#[derive(Debug, Clone)]
pub struct TrackMetadata {
    pub title: String,
    pub artist: String,
    pub album_artist: String,
    pub album: String,
    pub track_number: Option<i32>,
    pub disc_number: Option<i32>,
    pub year: Option<i32>,
    pub genre: Option<String>,
    pub duration_seconds: f64,
    pub format: String,
    pub sample_rate: i32,
    pub bits_per_sample: Option<i32>,
    pub bitrate_kbps: Option<i32>,
    pub channels: i32,
    pub is_lossless: bool,
    pub is_hi_res: bool,
    pub has_embedded_cover: bool,
    pub replaygain_track_gain: Option<f64>,
    pub replaygain_track_peak: Option<f64>,
    pub replaygain_album_gain: Option<f64>,
    pub replaygain_album_peak: Option<f64>,
}

pub fn read_track_metadata(path: &Path) -> std::result::Result<TrackMetadata, String> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    let tagged_file = Probe::open(path)
        .map_err(|e| format!("cannot open file: {e}"))?
        .guess_file_type()
        .map_err(|e| format!("cannot guess file type: {e}"))?
        .read()
        .map_err(|e| format!("cannot read tags/properties: {e}"))?;

    let props = tagged_file.properties();
    let tag = tagged_file
        .primary_tag()
        .or_else(|| tagged_file.first_tag());

    let file_stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Unknown")
        .to_string();
    let parent_album = path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .unwrap_or("Unknown Album")
        .to_string();
    let parent_artist = path
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .unwrap_or("Unknown Artist")
        .to_string();

    let title = tag
        .and_then(|t| t.title().map(|s| s.trim().to_string()))
        .filter(|s| !s.is_empty())
        .unwrap_or(file_stem);

    let artist = tag
        .and_then(|t| t.artist().map(|s| s.trim().to_string()))
        .filter(|s| !s.is_empty());

    let album_artist = tag
        .and_then(|t| t.get_string(&ItemKey::AlbumArtist).map(|s| s.trim().to_string()))
        .filter(|s| !s.is_empty());

    let resolved_artist = artist
        .clone()
        .or_else(|| album_artist.clone())
        .unwrap_or_else(|| parent_artist.clone());
    let resolved_album_artist = album_artist
        .or(artist)
        .unwrap_or(parent_artist);

    let album = tag
        .and_then(|t| t.album().map(|s| s.trim().to_string()))
        .filter(|s| !s.is_empty())
        .unwrap_or(parent_album);

    let track_number = tag.and_then(|t| t.track()).map(|n| n as i32);
    let disc_number = tag.and_then(|t| t.disk()).map(|n| n as i32);
    let year = tag.and_then(|t| t.year()).map(|y| y as i32);
    let genre = tag
        .and_then(|t| t.genre().map(|s| s.trim().to_string()))
        .filter(|s| !s.is_empty());

    let has_embedded_cover = tagged_file
        .tags()
        .iter()
        .any(|t| !t.pictures().is_empty());

    let rg_track_gain = tag.and_then(|t| parse_db(t.get_string(&ItemKey::ReplayGainTrackGain)));
    let rg_track_peak = tag.and_then(|t| parse_num(t.get_string(&ItemKey::ReplayGainTrackPeak)));
    let rg_album_gain = tag.and_then(|t| parse_db(t.get_string(&ItemKey::ReplayGainAlbumGain)));
    let rg_album_peak = tag.and_then(|t| parse_num(t.get_string(&ItemKey::ReplayGainAlbumPeak)));

    let file_type = tagged_file.file_type();
    let format = format_label(file_type, &ext);
    let duration_seconds = props.duration().as_secs_f64();
    let sample_rate = props.sample_rate().map(|r| r as i32).unwrap_or(44_100);
    let bits_per_sample = props.bit_depth().map(|b| b as i32);
    let bitrate_kbps = props.audio_bitrate().map(|b| b as i32);
    let channels = props.channels().map(|c| c as i32).unwrap_or(2);

    let is_lossless = matches!(
        file_type,
        FileType::Flac | FileType::Wav | FileType::Aiff | FileType::WavPack | FileType::Ape
    ) || matches!(ext.as_str(), "flac" | "wav" | "aiff" | "aif" | "alac" | "wv" | "ape" | "dsf" | "dff")
        || (file_type == FileType::Mp4 && bits_per_sample.is_some());

    let is_hi_res = is_lossless && (sample_rate > 48_000 || bits_per_sample.unwrap_or(16) > 16);

    Ok(TrackMetadata {
        title,
        artist: resolved_artist,
        album_artist: resolved_album_artist,
        album,
        track_number,
        disc_number,
        year,
        genre,
        duration_seconds,
        format,
        sample_rate,
        bits_per_sample,
        bitrate_kbps,
        channels,
        is_lossless,
        is_hi_res,
        has_embedded_cover,
        replaygain_track_gain: rg_track_gain,
        replaygain_track_peak: rg_track_peak,
        replaygain_album_gain: rg_album_gain,
        replaygain_album_peak: rg_album_peak,
    })
}

fn format_label(file_type: FileType, ext: &str) -> String {
    match file_type {
        FileType::Flac => "flac".into(),
        FileType::Mpeg => "mp3".into(),
        FileType::Wav => "wav".into(),
        FileType::Aiff => "aiff".into(),
        FileType::Vorbis => "ogg".into(),
        FileType::Opus => "opus".into(),
        FileType::WavPack => "wv".into(),
        FileType::Ape => "ape".into(),
        FileType::Mp4 => {
            if ext == "alac" {
                "alac".into()
            } else {
                "m4a".into()
            }
        }
        _ => ext.to_string(),
    }
}

fn parse_db(raw: Option<&str>) -> Option<f64> {
    let s = raw?.trim();
    let cleaned = s
        .strip_suffix("dB")
        .or_else(|| s.strip_suffix("db"))
        .or_else(|| s.strip_suffix("DB"))
        .unwrap_or(s)
        .trim();
    cleaned.parse::<f64>().ok()
}

fn parse_num(raw: Option<&str>) -> Option<f64> {
    raw?.trim().parse::<f64>().ok()
}

#[cfg(test)]
pub(crate) mod test_helpers {
    use std::path::Path;

    /// Writes a minimal valid PCM WAV file so lofty can parse real audio headers/properties.
    pub fn write_test_wav(path: &Path, sample_rate: u32, bits_per_sample: u16, channels: u16, frames: u32) {
        let bytes_per_sample = (bits_per_sample / 8) as u32;
        let data_size = frames * (channels as u32) * bytes_per_sample;
        let byte_rate = sample_rate * (channels as u32) * bytes_per_sample;
        let block_align = channels * (bits_per_sample / 8);
        let riff_size = 36 + data_size;

        let mut buf = Vec::with_capacity((44 + data_size) as usize);
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&riff_size.to_le_bytes());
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
        buf.extend_from_slice(&data_size.to_le_bytes());
        buf.resize((44 + data_size) as usize, 0u8);
        std::fs::write(path, buf).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::test_helpers::write_test_wav;
    use super::*;

    #[test]
    fn reads_standard_wav_properties_and_folder_fallbacks() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("Miles Davis").join("Kind of Blue");
        std::fs::create_dir_all(&dir).unwrap();
        let wav = dir.join("Blue in Green.wav");
        write_test_wav(&wav, 44_100, 16, 2, 44_100);

        let meta = read_track_metadata(&wav).unwrap();
        assert_eq!(meta.title, "Blue in Green");
        assert_eq!(meta.artist, "Miles Davis");
        assert_eq!(meta.album, "Kind of Blue");
        assert_eq!(meta.format, "wav");
        assert_eq!(meta.sample_rate, 44_100);
        assert_eq!(meta.bits_per_sample, Some(16));
        assert_eq!(meta.channels, 2);
        assert!(meta.is_lossless);
        assert!(!meta.is_hi_res);
        assert!((meta.duration_seconds - 1.0).abs() < 0.05);
    }

    #[test]
    fn detects_hi_res_lossless_wav() {
        let tmp = tempfile::tempdir().unwrap();
        let wav = tmp.path().join("hires.wav");
        write_test_wav(&wav, 96_000, 24, 2, 48_000);

        let meta = read_track_metadata(&wav).unwrap();
        assert_eq!(meta.sample_rate, 96_000);
        assert_eq!(meta.bits_per_sample, Some(24));
        assert!(meta.is_lossless);
        assert!(meta.is_hi_res);
    }

    #[test]
    fn rejects_missing_and_corrupt_files() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(read_track_metadata(&tmp.path().join("does-not-exist.flac")).is_err());

        let corrupt = tmp.path().join("broken.flac");
        std::fs::write(&corrupt, b"not a valid flac stream").unwrap();
        assert!(read_track_metadata(&corrupt).is_err());
    }

    #[test]
    fn parses_replaygain_db_values_and_rejects_garbage() {
        assert_eq!(parse_db(Some("-6.5 dB")), Some(-6.5));
        assert_eq!(parse_db(Some("+1.25DB")), Some(1.25));
        assert_eq!(parse_db(Some("0")), Some(0.0));
        assert_eq!(parse_db(Some("invalid")), None);
        assert_eq!(parse_db(None), None);
    }
}
