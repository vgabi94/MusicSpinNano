pub mod decoder;
pub mod dsp;
pub mod equalizer;
pub mod loudness;
pub mod normalization;
pub mod output;

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::db::TrackRecord;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PcmFormat {
    pub sample_rate: u32,
    pub channels: u16,
    pub bits_per_sample: u16,
}

impl PcmFormat {
    pub const fn new(sample_rate: u32, channels: u16, bits_per_sample: u16) -> Self {
        Self {
            sample_rate,
            channels,
            bits_per_sample,
        }
    }

    pub fn matches_gapless(&self, other: &Self) -> bool {
        self.sample_rate == other.sample_rate
            && self.channels == other.channels
            && self.bits_per_sample == other.bits_per_sample
    }

    pub fn bytes_per_frame(&self) -> usize {
        self.channels as usize * (self.bits_per_sample as usize / 8).max(1)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioDeviceInfo {
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OutputNotice {
    ExclusiveFellBackToShared { reason: String },
    ExclusiveDithered16Bit,
    DeviceFallbackToDefault { missing_device: String },
}

pub fn supported_formats() -> &'static [&'static str] {
    &[
        "flac", "alac", "wav", "aiff", "mp3", "aac", "m4a", "ogg", "pcm",
    ]
}

/// MusicSpin-parity track format badge representation:
/// bold format `name` ("FLAC", "MP3", "WAV", ...) + comma-separated `details`
/// ("24 bit, 96 kHz, 2840k, Stereo" or "44.1 kHz, 320k, Stereo" for lossy files).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackFormat {
    pub name: String,
    pub details: String,
    pub is_hi_res: bool,
}

impl TrackFormat {
    pub fn from_track(track: &TrackRecord) -> Self {
        let fmt_lower = track.format.trim().to_ascii_lowercase();
        let ext = Path::new(&track.path)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let is_dsd = fmt_lower == "dsd" || ext == "dsf" || ext == "dff";

        let name = if is_dsd && track.sample_rate >= 44_100 {
            format!("DSD{}", track.sample_rate / 44_100)
        } else {
            match fmt_lower.as_str() {
                "pcm" | "wav" | "aiff" | "aif" => {
                    if ext == "aif" || ext == "aiff" || ext == "aifc" || fmt_lower == "aiff" || fmt_lower == "aif" {
                        "AIFF".to_string()
                    } else {
                        "WAV".to_string()
                    }
                }
                "opus" => "Opus".to_string(),
                "vorbis" | "ogg" => "Vorbis".to_string(),
                "wavpack" | "wv" => "WavPack".to_string(),
                "musepack" | "mpc" => "Musepack".to_string(),
                "m4a" => {
                    if track.is_lossless {
                        "ALAC".to_string()
                    } else {
                        "AAC".to_string()
                    }
                }
                "" => {
                    if ext.is_empty() {
                        "—".to_string()
                    } else {
                        ext.to_ascii_uppercase()
                    }
                }
                other => other.to_ascii_uppercase(),
            }
        };

        let mut parts: Vec<String> = Vec::with_capacity(4);
        if (track.is_lossless || is_dsd) && track.bits_per_sample.unwrap_or(0) > 0 {
            parts.push(format!("{} bit", track.bits_per_sample.unwrap()));
        }
        if track.sample_rate > 0 {
            parts.push(format_sample_rate(track.sample_rate));
        }
        if let Some(kbps) = track.bitrate_kbps.filter(|&k| k > 0) {
            parts.push(format!("{kbps}k"));
        }
        if track.channels > 0 {
            let ch = match track.channels {
                1 => "Mono".to_string(),
                2 => "Stereo".to_string(),
                n => format!("{n} channels"),
            };
            parts.push(ch);
        }

        Self {
            name,
            details: parts.join(", "),
            is_hi_res: track.is_hi_res,
        }
    }
}

fn format_sample_rate(hz: i32) -> String {
    if hz >= 1_000_000 {
        let mhz = (hz as f64 / 1_000_000.0 * 10.0).round() / 10.0;
        if (mhz - mhz.trunc()).abs() < 1e-6 {
            format!("{} MHz", mhz as i64)
        } else {
            format!("{mhz:.1} MHz")
        }
    } else {
        let khz = (hz as f64 / 1_000.0 * 10.0).round() / 10.0;
        if (khz - khz.trunc()).abs() < 1e-6 {
            format!("{} kHz", khz as i64)
        } else {
            format!("{khz:.1} kHz")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::album_key;

    fn sample_track(
        path: &str,
        format: &str,
        sample_rate: i32,
        bits: Option<i32>,
        kbps: Option<i32>,
        channels: i32,
        lossless: bool,
        hi_res: bool,
    ) -> TrackRecord {
        TrackRecord {
            id: "1".into(),
            path: path.into(),
            path_key: path.to_lowercase(),
            folder_id: "f".into(),
            title: "T".into(),
            artist: "A".into(),
            album_artist: "A".into(),
            album: "Al".into(),
            album_id: album_key("A", "Al"),
            track_number: Some(1),
            disc_number: Some(1),
            year: Some(2024),
            genre: None,
            duration_seconds: 200.0,
            format: format.into(),
            sample_rate,
            bits_per_sample: bits,
            bitrate_kbps: kbps,
            channels,
            is_lossless: lossless,
            is_hi_res: hi_res,
            has_embedded_cover: false,
            replaygain_track_gain: None,
            replaygain_track_peak: None,
            replaygain_album_gain: None,
            replaygain_album_peak: None,
            size_bytes: 1024,
            modified_utc: 0,
        }
    }

    #[test]
    fn track_format_matches_musicspin_for_lossless_hires_and_lossy() {
        let hires = sample_track("a.flac", "flac", 96_000, Some(24), Some(2840), 2, true, true);
        let tf = TrackFormat::from_track(&hires);
        assert_eq!(tf.name, "FLAC");
        assert_eq!(tf.details, "24 bit, 96 kHz, 2840k, Stereo");
        assert!(tf.is_hi_res);

        // Lossy omits bit depth
        let mp3 = sample_track("b.mp3", "mp3", 44_100, Some(16), Some(320), 2, false, false);
        let tf2 = TrackFormat::from_track(&mp3);
        assert_eq!(tf2.name, "MP3");
        assert_eq!(tf2.details, "44.1 kHz, 320k, Stereo");
        assert!(!tf2.is_hi_res);

        // Mono AIFF & multichannel WAV
        let aiff = sample_track("c.aiff", "pcm", 48_000, Some(16), None, 1, true, false);
        let tf3 = TrackFormat::from_track(&aiff);
        assert_eq!(tf3.name, "AIFF");
        assert_eq!(tf3.details, "16 bit, 48 kHz, Mono");

        let multi = sample_track("d.wav", "wav", 192_000, Some(24), Some(9216), 6, true, true);
        let tf4 = TrackFormat::from_track(&multi);
        assert_eq!(tf4.name, "WAV");
        assert_eq!(tf4.details, "24 bit, 192 kHz, 9216k, 6 channels");

        // M4A distinguishes ALAC vs AAC
        let alac = sample_track("e.m4a", "m4a", 44_100, Some(16), Some(900), 2, true, false);
        assert_eq!(TrackFormat::from_track(&alac).name, "ALAC");
        let aac = sample_track("f.m4a", "m4a", 44_100, None, Some(256), 2, false, false);
        assert_eq!(TrackFormat::from_track(&aac).name, "AAC");
    }
}
