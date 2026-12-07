use serde::{Deserialize, Serialize};

use crate::db::TrackRecord;
use crate::settings::AppSettings;

pub const DEFAULT_TARGET_LUFS: f64 = -18.0;
pub const MIN_TARGET_LUFS: f64 = -30.0;
pub const MAX_TARGET_LUFS: f64 = -8.0;
pub const MIN_PREAMP_DB: f64 = -12.0;
pub const MAX_PREAMP_DB: f64 = 12.0;
pub const REPLAYGAIN_REFERENCE_LUFS: f64 = -18.0;
pub const MAX_BOOST_DB: f64 = 6.0;
pub const MAX_CUT_DB: f64 = -40.0;
const UNITY_BELOW_DB: f64 = 0.005;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NormalizationMode {
    #[default]
    Off,
    Track,
    Album,
    Auto,
}

impl NormalizationMode {
    pub fn parse(text: &str) -> Self {
        match text.trim().to_ascii_lowercase().as_str() {
            "track" => Self::Track,
            "album" => Self::Album,
            "auto" | "on" | "true" | "yes" | "1" => Self::Auto,
            _ => Self::Off,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Track => "track",
            Self::Album => "album",
            Self::Auto => "auto",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct NormalizationSettings {
    pub mode: NormalizationMode,
    pub target_lufs: f64,
    pub preamp_db: f64,
}

impl Default for NormalizationSettings {
    fn default() -> Self {
        Self {
            mode: NormalizationMode::Off,
            target_lufs: DEFAULT_TARGET_LUFS,
            preamp_db: 0.0,
        }
    }
}

impl NormalizationSettings {
    pub fn from_app_settings(s: &AppSettings) -> Self {
        Self {
            mode: NormalizationMode::parse(&s.normalization),
            target_lufs: s.normalization_target_lufs,
            preamp_db: s.normalization_preamp_db,
        }
        .clamped()
    }

    pub fn clamped(&self) -> Self {
        Self {
            mode: self.mode,
            target_lufs: if self.target_lufs.is_finite() {
                self.target_lufs.clamp(MIN_TARGET_LUFS, MAX_TARGET_LUFS)
            } else {
                DEFAULT_TARGET_LUFS
            },
            preamp_db: if self.preamp_db.is_finite() {
                self.preamp_db.clamp(MIN_PREAMP_DB, MAX_PREAMP_DB)
            } else {
                0.0
            },
        }
    }

    pub fn is_on(&self) -> bool {
        self.mode != NormalizationMode::Off
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GainSource {
    Off,
    Unknown,
    TrackTag,
    AlbumTag,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NormalizationGain {
    pub linear: f64,
    pub db: f64,
    pub source: GainSource,
    pub limited: bool,
}

impl NormalizationGain {
    pub fn unity(source: GainSource) -> Self {
        Self {
            linear: 1.0,
            db: 0.0,
            source,
            limited: false,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct TrackReplayGain {
    pub track_gain_db: Option<f64>,
    pub track_peak: Option<f64>,
    pub album_gain_db: Option<f64>,
    pub album_peak: Option<f64>,
    pub album_context: bool,
}

impl TrackReplayGain {
    pub fn from_track(track: &TrackRecord, album_context: bool) -> Self {
        Self {
            track_gain_db: track.replaygain_track_gain,
            track_peak: track.replaygain_track_peak,
            album_gain_db: track.replaygain_album_gain,
            album_peak: track.replaygain_album_peak,
            album_context,
        }
    }
}

fn valid_gain(v: Option<f64>) -> Option<f64> {
    v.filter(|&x| x.is_finite() && (-60.0..=60.0).contains(&x))
}

fn valid_peak(v: Option<f64>) -> Option<f64> {
    v.filter(|&x| x.is_finite() && x > 0.0 && x <= 10.0)
}

/// MusicSpin-parity ReplayGain gain calculator (`GainCalculator.Compute`):
/// - Picks album gain in album context (`Album` mode, or `Auto` mode when playing adjacent tracks from the same album in order),
///   otherwise track gain.
/// - Applies peak-limiting ceiling (`-20 * log10(peak)`, or `0 dB` when peak is absent so unknown-peak tracks are never boosted).
/// - Clamps to `[-40, +6] dB` and returns exact `1.0` when `|db| < 0.005 dB`.
pub fn compute_gain(settings: &NormalizationSettings, rg: &TrackReplayGain) -> NormalizationGain {
    let s = settings.clamped();
    if s.mode == NormalizationMode::Off {
        return NormalizationGain::unity(GainSource::Off);
    }

    let want_album = s.mode == NormalizationMode::Album
        || (s.mode == NormalizationMode::Auto && rg.album_context);

    let (mut db, peak, source) = if want_album {
        if let Some(album_gain) = valid_gain(rg.album_gain_db) {
            (
                album_gain + (s.target_lufs - REPLAYGAIN_REFERENCE_LUFS),
                valid_peak(rg.album_peak).or_else(|| valid_peak(rg.track_peak)),
                GainSource::AlbumTag,
            )
        } else if let Some(track_gain) = valid_gain(rg.track_gain_db) {
            (
                track_gain + (s.target_lufs - REPLAYGAIN_REFERENCE_LUFS),
                valid_peak(rg.track_peak),
                GainSource::TrackTag,
            )
        } else {
            return NormalizationGain::unity(GainSource::Unknown);
        }
    } else if let Some(track_gain) = valid_gain(rg.track_gain_db) {
        (
            track_gain + (s.target_lufs - REPLAYGAIN_REFERENCE_LUFS),
            valid_peak(rg.track_peak),
            GainSource::TrackTag,
        )
    } else {
        return NormalizationGain::unity(GainSource::Unknown);
    };

    db += s.preamp_db;
    let ceiling = peak.map(|p| -20.0 * p.log10()).unwrap_or(0.0);
    let mut limited = false;
    if db > ceiling {
        db = ceiling;
        limited = true;
    }

    if !db.is_finite() {
        return NormalizationGain::unity(GainSource::Unknown);
    }

    db = db.clamp(MAX_CUT_DB, MAX_BOOST_DB);
    if db.abs() < UNITY_BELOW_DB {
        return NormalizationGain {
            linear: 1.0,
            db: 0.0,
            source,
            limited,
        };
    }

    NormalizationGain {
        linear: 10.0_f64.powf(db / 20.0),
        db,
        source,
        limited,
    }
}

/// True when `item` plays as part of its album in order (not shuffled, not radio, non-empty album,
/// and the immediately preceding or following track belongs to the same album + album artist).
pub fn is_album_context(
    item: &TrackRecord,
    previous: Option<&TrackRecord>,
    next: Option<&TrackRecord>,
    shuffled: bool,
    radio: bool,
) -> bool {
    if shuffled || radio || item.album.trim().is_empty() {
        return false;
    }
    let same = |other: Option<&TrackRecord>| {
        other.is_some_and(|o| {
            o.album.eq_ignore_ascii_case(&item.album)
                && o.album_artist.eq_ignore_ascii_case(&item.album_artist)
        })
    };
    same(previous) || same(next)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_gain_honors_mode_peak_ceiling_and_unity_bypass() {
        let rg = TrackReplayGain {
            track_gain_db: Some(-6.0),
            track_peak: Some(0.95),
            album_gain_db: Some(-3.0),
            album_peak: Some(0.98),
            album_context: true,
        };

        // Off -> bit-exact unity
        let off = compute_gain(&NormalizationSettings::default(), &rg);
        assert_eq!(off.linear, 1.0);
        assert_eq!(off.source, GainSource::Off);

        // Auto + album_context -> chooses album gain (-3 dB)
        let auto_s = NormalizationSettings {
            mode: NormalizationMode::Auto,
            ..Default::default()
        };
        let auto_g = compute_gain(&auto_s, &rg);
        assert_eq!(auto_g.source, GainSource::AlbumTag);
        assert!((auto_g.db - (-3.0)).abs() < 1e-6);
        assert!(!auto_g.limited);

        // Track mode ignores album_context -> chooses track gain (-6 dB)
        let track_s = NormalizationSettings {
            mode: NormalizationMode::Track,
            ..Default::default()
        };
        let track_g = compute_gain(&track_s, &rg);
        assert_eq!(track_g.source, GainSource::TrackTag);
        assert!((track_g.db - (-6.0)).abs() < 1e-6);
        assert!((track_g.linear - 0.501187).abs() < 1e-3);

        // Peak limiting: +5 dB track with peak 0.8 (ceiling ~ +1.938 dB) is peak-limited!
        let quiet = TrackReplayGain {
            track_gain_db: Some(5.0),
            track_peak: Some(0.8),
            album_gain_db: None,
            album_peak: None,
            album_context: false,
        };
        let limited = compute_gain(&auto_s, &quiet);
        assert!(limited.limited);
        assert!((limited.db - (-20.0 * 0.8_f64.log10())).abs() < 1e-4);

        // Unknown peak never boosts above 0 dB
        let no_peak = TrackReplayGain {
            track_gain_db: Some(4.0),
            track_peak: None,
            album_gain_db: None,
            album_peak: None,
            album_context: false,
        };
        let safe = compute_gain(&auto_s, &no_peak);
        assert!(safe.limited);
        assert_eq!(safe.linear, 1.0);

        // Very quiet track capped at +6 dB max boost
        let super_quiet = TrackReplayGain {
            track_gain_db: Some(18.0),
            track_peak: Some(0.05),
            album_gain_db: None,
            album_peak: None,
            album_context: false,
        };
        let capped = compute_gain(&auto_s, &super_quiet);
        assert_eq!(capped.db, MAX_BOOST_DB);
    }

    #[test]
    fn mode_parsing_target_lufs_preamp_and_corrupt_tags_behave_safely() {
        assert_eq!(NormalizationMode::parse("off"), NormalizationMode::Off);
        assert_eq!(NormalizationMode::parse("false"), NormalizationMode::Off);
        assert_eq!(NormalizationMode::parse("track"), NormalizationMode::Track);
        assert_eq!(NormalizationMode::parse("ALBUM"), NormalizationMode::Album);
        assert_eq!(NormalizationMode::parse("auto"), NormalizationMode::Auto);
        assert_eq!(NormalizationMode::parse("on"), NormalizationMode::Auto);
        assert_eq!(NormalizationMode::parse("1"), NormalizationMode::Auto);
        assert_eq!(NormalizationMode::parse("garbage"), NormalizationMode::Off);

        // Settings clamping handles NaN, Inf, and extreme values
        let clamped = NormalizationSettings {
            mode: NormalizationMode::Auto,
            target_lufs: f64::NAN,
            preamp_db: 99.0,
        }
        .clamped();
        assert_eq!(clamped.target_lufs, DEFAULT_TARGET_LUFS);
        assert_eq!(clamped.preamp_db, MAX_PREAMP_DB);

        // Broadcast target -23 LUFS shifts a -3 dB RG tag down by another -5 dB -> -8 dB
        let ebu_s = NormalizationSettings {
            mode: NormalizationMode::Track,
            target_lufs: -23.0,
            preamp_db: -2.0,
        };
        let rg = TrackReplayGain {
            track_gain_db: Some(-3.0),
            track_peak: Some(0.9),
            album_gain_db: None,
            album_peak: None,
            album_context: false,
        };
        let g = compute_gain(&ebu_s, &rg);
        assert!((g.db - (-10.0)).abs() < 1e-6);

        // Album mode falls back to track gain when album gain is absent, and uses track peak when album peak is absent
        let album_mode = NormalizationSettings {
            mode: NormalizationMode::Album,
            ..Default::default()
        };
        let fallback_g = compute_gain(&album_mode, &rg);
        assert_eq!(fallback_g.source, GainSource::TrackTag);
        assert!((fallback_g.db - (-3.0)).abs() < 1e-6);

        let album_no_peak = TrackReplayGain {
            track_gain_db: Some(-1.0),
            track_peak: Some(0.5),
            album_gain_db: Some(3.0),
            album_peak: None,
            album_context: true,
        };
        let g_alb = compute_gain(&album_mode, &album_no_peak);
        assert_eq!(g_alb.source, GainSource::AlbumTag);
        assert!(!g_alb.limited);
        assert!((g_alb.db - 3.0).abs() < 1e-6);

        // Extreme cut clamped to MAX_CUT_DB (-40 dB)
        let extreme_cut = TrackReplayGain {
            track_gain_db: Some(-50.0),
            track_peak: Some(1.0),
            ..Default::default()
        };
        assert_eq!(compute_gain(&album_mode, &extreme_cut).db, MAX_CUT_DB);

        // Unity below 0.005 dB stays bit-exact 1.0
        let tiny = TrackReplayGain {
            track_gain_db: Some(0.004),
            track_peak: Some(0.5),
            ..Default::default()
        };
        let g_tiny = compute_gain(&album_mode, &tiny);
        assert_eq!(g_tiny.linear, 1.0);
        assert_eq!(g_tiny.db, 0.0);

        // Corrupt / non-finite / out-of-range tags are safely ignored -> GainSource::Unknown unity
        let corrupt = TrackReplayGain {
            track_gain_db: Some(f64::NAN),
            track_peak: Some(-1.0),
            album_gain_db: Some(999.0),
            album_peak: Some(0.0),
            album_context: true,
        };
        let g_corrupt = compute_gain(&album_mode, &corrupt);
        assert_eq!(g_corrupt.source, GainSource::Unknown);
        assert_eq!(g_corrupt.linear, 1.0);
    }

    #[test]
    fn is_album_context_handles_neighbors_artists_shuffle_and_radio() {
        let mk = |album: &str, artist: &str| TrackRecord {
            id: "id".into(),
            path: "/a.flac".into(),
            path_key: "/a.flac".into(),
            folder_id: "f".into(),
            title: "T".into(),
            artist: artist.into(),
            album_artist: artist.into(),
            album: album.into(),
            album_id: "alb".into(),
            track_number: Some(1),
            disc_number: Some(1),
            year: Some(2000),
            genre: None,
            duration_seconds: 100.0,
            format: "FLAC".into(),
            sample_rate: 44_100,
            bits_per_sample: Some(16),
            bitrate_kbps: None,
            channels: 2,
            is_lossless: true,
            is_hi_res: false,
            has_embedded_cover: false,
            replaygain_track_gain: None,
            replaygain_track_peak: None,
            replaygain_album_gain: None,
            replaygain_album_peak: None,
            size_bytes: 10,
            modified_utc: 0,
        };

        let t1 = mk("Discovery", "Daft Punk");
        let t2 = mk("discovery", "daft punk"); // case-insensitive match
        let other_artist = mk("Discovery", "Mike Oldfield");
        let other_album = mk("Homework", "Daft Punk");
        let no_album = mk("   ", "Daft Punk");

        assert!(is_album_context(&t1, None, Some(&t2), false, false));
        assert!(is_album_context(&t1, Some(&t2), None, false, false));
        assert!(!is_album_context(&t1, Some(&other_artist), Some(&other_album), false, false));
        assert!(!is_album_context(&no_album, Some(&no_album), Some(&no_album), false, false));
        // Shuffle & Radio always disable album context
        assert!(!is_album_context(&t1, Some(&t2), Some(&t2), true, false));
        assert!(!is_album_context(&t1, Some(&t2), Some(&t2), false, true));
    }
}
