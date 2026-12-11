use serde::{Deserialize, Serialize};

use std::collections::BTreeMap;

use crate::audio::PcmFormat;
use crate::settings::AppSettings;
use crate::{Error, Result};

pub const BAND_COUNT: usize = 10;
pub const BANDS_HZ: [f64; BAND_COUNT] = [
    31.25, 62.5, 125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0, 16000.0,
];
pub const BAND_LABELS: [&str; BAND_COUNT] = [
    "31", "62", "125", "250", "500", "1k", "2k", "4k", "8k", "16k",
];
pub const MIN_GAIN_DB: f64 = -12.0;
pub const MAX_GAIN_DB: f64 = 12.0;
pub const MIN_PREAMP_DB: f64 = -12.0;
pub const MAX_PREAMP_DB: f64 = 12.0;
pub const FILTER_Q: f64 = std::f64::consts::SQRT_2;
pub const MAX_CENTRE_FRACTION: f64 = 0.45;
pub const FADE_MILLISECONDS: u32 = 20;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EqualizerPreset {
    pub id: &'static str,
    pub label: &'static str,
    pub gains: [f64; BAND_COUNT],
}

pub const BUILTIN_PRESETS: &[EqualizerPreset] = &[
    EqualizerPreset {
        id: "flat",
        label: "Flat",
        gains: [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
    },
    EqualizerPreset {
        id: "bass-boost",
        label: "Bass boost",
        gains: [6.0, 5.0, 4.0, 2.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
    },
    EqualizerPreset {
        id: "treble-boost",
        label: "Treble boost",
        gains: [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 3.0, 5.0, 6.0],
    },
    EqualizerPreset {
        id: "rock",
        label: "Rock",
        gains: [5.0, 4.0, 2.0, -1.0, -2.0, -1.0, 1.0, 3.0, 4.0, 5.0],
    },
    EqualizerPreset {
        id: "pop",
        label: "Pop",
        gains: [-1.0, 1.0, 3.0, 4.0, 3.0, 0.0, -1.0, -1.0, 1.0, 2.0],
    },
    EqualizerPreset {
        id: "jazz",
        label: "Jazz",
        gains: [3.0, 2.0, 1.0, 2.0, -1.0, -1.0, 0.0, 1.0, 2.0, 3.0],
    },
    EqualizerPreset {
        id: "classical",
        label: "Classical",
        gains: [4.0, 3.0, 2.0, 1.0, -1.0, -1.0, 0.0, 2.0, 3.0, 4.0],
    },
    EqualizerPreset {
        id: "vocal",
        label: "Vocal",
        gains: [-3.0, -2.0, -1.0, 1.0, 3.0, 4.0, 3.0, 1.0, 0.0, -1.0],
    },
    EqualizerPreset {
        id: "loudness",
        label: "Loudness",
        gains: [6.0, 4.0, 1.0, 0.0, -1.0, 0.0, -1.0, 1.0, 4.0, 5.0],
    },
    EqualizerPreset {
        id: "electronic",
        label: "Electronic",
        gains: [5.0, 4.0, 1.0, 0.0, -2.0, 1.0, 0.0, 1.0, 4.0, 5.0],
    },
    EqualizerPreset {
        id: "acoustic",
        label: "Acoustic",
        gains: [3.0, 3.0, 2.0, 1.0, 1.0, 1.0, 2.0, 2.0, 2.0, 1.0],
    },
];

pub fn normalize_preset_name(name: &str) -> String {
    name.trim()
        .replace([' ', '_'], "-")
        .to_ascii_lowercase()
}

pub fn find_builtin_preset(name: &str) -> Option<&'static EqualizerPreset> {
    let norm = normalize_preset_name(name);
    BUILTIN_PRESETS.iter().find(|p| p.id == norm)
}

pub fn matching_builtin_preset(gains: &[f64; BAND_COUNT]) -> Option<&'static EqualizerPreset> {
    BUILTIN_PRESETS.iter().find(|p| {
        p.gains
            .iter()
            .zip(gains.iter())
            .all(|(a, b)| (a - b).abs() < 0.05)
    })
}

pub fn format_preset_label(key: &str) -> String {
    if let Some(p) = find_builtin_preset(key) {
        return p.label.to_string();
    }
    key.split(['-', '_', ' '])
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => {
                    let mut s = first.to_uppercase().to_string();
                    s.push_str(chars.as_str());
                    s
                }
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn list_user_presets(settings: &AppSettings) -> Vec<(String, [f64; BAND_COUNT])> {
    let Some(map) = settings.equalizer_presets.as_ref() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (k, v) in map {
        let key = normalize_preset_name(k);
        if key.is_empty() || find_builtin_preset(&key).is_some() || v.len() != BAND_COUNT {
            continue;
        }
        let mut arr = [0.0; BAND_COUNT];
        for (i, &g) in v.iter().enumerate() {
            arr[i] = if g.is_finite() {
                g.clamp(MIN_GAIN_DB, MAX_GAIN_DB)
            } else {
                0.0
            };
        }
        if !out.iter().any(|(existing, _)| existing == &key) {
            out.push((key, arr));
        }
    }
    out
}

pub fn matching_any_preset(
    settings: &AppSettings,
    gains: &[f64; BAND_COUNT],
) -> Option<String> {
    if let Some(p) = matching_builtin_preset(gains) {
        return Some(p.id.to_string());
    }
    list_user_presets(settings).into_iter().find_map(|(id, g)| {
        g.iter()
            .zip(gains.iter())
            .all(|(a, b)| (a - b).abs() < 0.05)
            .then_some(id)
    })
}

/// Looks up a built-in OR user-saved preset by name (case/space/dash insensitive).
pub fn find_any_preset(
    settings: &AppSettings,
    name: &str,
) -> Option<(String, [f64; BAND_COUNT])> {
    if let Some(p) = find_builtin_preset(name) {
        return Some((p.id.to_string(), p.gains));
    }
    let key = normalize_preset_name(name);
    if key.is_empty() {
        return None;
    }
    let map = settings.equalizer_presets.as_ref()?;
    for (k, v) in map {
        if normalize_preset_name(k) == key && v.len() == BAND_COUNT {
            let mut arr = [0.0; BAND_COUNT];
            for (i, &g) in v.iter().enumerate() {
                arr[i] = if g.is_finite() {
                    g.clamp(MIN_GAIN_DB, MAX_GAIN_DB)
                } else {
                    0.0
                };
            }
            return Some((key, arr));
        }
    }
    None
}

/// Saves or updates a custom user EQ preset in `AppSettings`. Built-in preset names are rejected.
pub fn save_user_preset(
    settings: &mut AppSettings,
    name: &str,
    gains: &[f64; BAND_COUNT],
) -> Result<String> {
    let key = normalize_preset_name(name);
    if key.is_empty() {
        return Err(Error::InvalidArgument("preset name cannot be empty".into()));
    }
    if find_builtin_preset(&key).is_some() {
        return Err(Error::InvalidArgument(format!(
            "cannot overwrite built-in preset '{key}'"
        )));
    }
    let clamped: Vec<f64> = gains
        .iter()
        .map(|&g| {
            if g.is_finite() {
                g.clamp(MIN_GAIN_DB, MAX_GAIN_DB)
            } else {
                0.0
            }
        })
        .collect();
    let map = settings
        .equalizer_presets
        .get_or_insert_with(BTreeMap::new);
    map.insert(key.clone(), clamped);
    Ok(key)
}

/// Deletes a custom user EQ preset from `AppSettings`.
pub fn delete_user_preset(settings: &mut AppSettings, name: &str) -> Result<bool> {
    let key = normalize_preset_name(name);
    if key.is_empty() {
        return Err(Error::InvalidArgument("preset name cannot be empty".into()));
    }
    if find_builtin_preset(&key).is_some() {
        return Err(Error::InvalidArgument(format!(
            "cannot delete built-in preset '{key}'"
        )));
    }
    let Some(map) = settings.equalizer_presets.as_mut() else {
        return Ok(false);
    };
    let before = map.len();
    map.retain(|k, _| normalize_preset_name(k) != key);
    Ok(map.len() != before)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EqualizerSettings {
    pub enabled: bool,
    pub gains: [f64; BAND_COUNT],
    pub preamp_db: f64,
    pub preset: Option<String>,
}

impl Default for EqualizerSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            gains: [0.0; BAND_COUNT],
            preamp_db: 0.0,
            preset: Some("flat".to_string()),
        }
    }
}

impl EqualizerSettings {
    pub fn from_app_settings(s: &AppSettings) -> Self {
        let mut gains = [0.0; BAND_COUNT];
        if let Some(g) = &s.equalizer_gains {
            if g.len() == BAND_COUNT {
                for (dst, &val) in gains.iter_mut().zip(g.iter()) {
                    *dst = if val.is_finite() {
                        val.clamp(MIN_GAIN_DB, MAX_GAIN_DB)
                    } else {
                        0.0
                    };
                }
            }
        } else if let Some(preset_name) = &s.equalizer_preset {
            if let Some((_, preset_gains)) = find_any_preset(s, preset_name) {
                gains = preset_gains;
            }
        }
        let preamp_db = if s.equalizer_preamp_db.is_finite() {
            s.equalizer_preamp_db.clamp(MIN_PREAMP_DB, MAX_PREAMP_DB)
        } else {
            0.0
        };
        let preset = s
            .equalizer_preset
            .as_deref()
            .map(normalize_preset_name)
            .filter(|p| !p.is_empty());
        Self {
            enabled: s.equalizer_enabled,
            gains,
            preamp_db,
            preset,
        }
    }

    pub fn apply_to_app_settings(&self, s: &mut AppSettings) {
        let clamped = self.clamped();
        s.equalizer_enabled = clamped.enabled;
        s.equalizer_gains = Some(clamped.gains.to_vec());
        s.equalizer_preamp_db = clamped.preamp_db;
        s.equalizer_preset = clamped.preset;
    }

    pub fn clamped(&self) -> Self {
        let mut gains = [0.0; BAND_COUNT];
        for (dst, &val) in gains.iter_mut().zip(self.gains.iter()) {
            *dst = if val.is_finite() {
                val.clamp(MIN_GAIN_DB, MAX_GAIN_DB)
            } else {
                0.0
            };
        }
        let preamp_db = if self.preamp_db.is_finite() {
            self.preamp_db.clamp(MIN_PREAMP_DB, MAX_PREAMP_DB)
        } else {
            0.0
        };
        let preset = self
            .preset
            .as_deref()
            .map(normalize_preset_name)
            .filter(|p| !p.is_empty());
        Self {
            enabled: self.enabled,
            gains,
            preamp_db,
            preset,
        }
    }

    /// True only when enabled AND at least one band or preamp is non-zero.
    /// Off or flat leaves samples completely untouched (bit-exact).
    pub fn is_active(&self) -> bool {
        self.enabled
            && (self.preamp_db.abs() > 1e-6 || self.gains.iter().any(|&g| g.abs() > 1e-6))
    }

    pub fn headroom_db(&self, sample_rate: u32) -> f64 {
        if !self.is_active() {
            return 0.0;
        }
        let mut filters = [Biquad::IDENTITY; BAND_COUNT];
        let (_, _, headroom) = design_equalizer(self, sample_rate, &mut filters);
        headroom
    }

    pub fn display_preset_label(&self) -> String {
        if let Some(p) = self.preset.as_deref().and_then(find_builtin_preset) {
            return p.label.to_string();
        }
        if let Some(p) = matching_builtin_preset(&self.gains) {
            return p.label.to_string();
        }
        "Custom".to_string()
    }

    pub fn display_preset_label_with_settings(&self, settings: &AppSettings) -> String {
        if let Some(name) = self.preset.as_deref() {
            if let Some((id, _)) = find_any_preset(settings, name) {
                return format_preset_label(&id);
            }
        }
        if let Some(id) = matching_any_preset(settings, &self.gains) {
            return format_preset_label(&id);
        }
        "Custom".to_string()
    }
}

/// One biquad filter normalized so `a0 = 1`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Biquad {
    pub b0: f64,
    pub b1: f64,
    pub b2: f64,
    pub a1: f64,
    pub a2: f64,
}

impl Biquad {
    pub const IDENTITY: Self = Self {
        b0: 1.0,
        b1: 0.0,
        b2: 0.0,
        a1: 0.0,
        a2: 0.0,
    };

    /// RBJ "Audio EQ Cookbook" peaking filter (`Q = sqrt(2)` = 1 octave).
    pub fn peaking(centre_hz: f64, gain_db: f64, q: f64, sample_rate: u32) -> Self {
        let a = 10.0_f64.powf(gain_db / 40.0);
        let w0 = 2.0 * std::f64::consts::PI * centre_hz / f64::from(sample_rate);
        let cos = w0.cos();
        let alpha = w0.sin() / (2.0 * q);
        let a0 = 1.0 + (alpha / a);
        Self {
            b0: (1.0 + (alpha * a)) / a0,
            b1: (-2.0 * cos) / a0,
            b2: (1.0 - (alpha * a)) / a0,
            a1: (-2.0 * cos) / a0,
            a2: (1.0 - (alpha / a)) / a0,
        }
    }

    /// Frequency response magnitude `|H(e^{jω})|` at `hz`.
    pub fn magnitude(&self, hz: f64, sample_rate: u32) -> f64 {
        let w = 2.0 * std::f64::consts::PI * hz / f64::from(sample_rate);
        let (c1, s1) = (w.cos(), w.sin());
        let (c2, s2) = ((2.0 * w).cos(), (2.0 * w).sin());
        let nr = self.b0 + self.b1 * c1 + self.b2 * c2;
        let ni = -(self.b1 * s1) - (self.b2 * s2);
        let dr = 1.0 + self.a1 * c1 + self.a2 * c2;
        let di = -(self.a1 * s1) - (self.a2 * s2);
        ((nr * nr + ni * ni) / (dr * dr + di * di)).sqrt()
    }
}

/// Designs peaking biquads for all non-zero bands below `0.45 * sample_rate` and computes
/// automatic clip-safe headroom matching MusicSpin's `EqualizerDesign.Design`.
/// Returns `(active_filter_count, linear_gain, headroom_db)`.
pub fn design_equalizer(
    settings: &EqualizerSettings,
    sample_rate: u32,
    out_filters: &mut [Biquad; BAND_COUNT],
) -> (usize, f64, f64) {
    let mut count = 0usize;
    let sr_f = f64::from(sample_rate);
    for (i, &centre) in BANDS_HZ.iter().enumerate() {
        let g = settings.gains[i];
        if g.abs() > 1e-6 && g.is_finite() && sample_rate > 0 && centre < MAX_CENTRE_FRACTION * sr_f
        {
            out_filters[count] =
                Biquad::peaking(centre, g.clamp(MIN_GAIN_DB, MAX_GAIN_DB), FILTER_Q, sample_rate);
            count += 1;
        }
    }

    let preamp = if settings.preamp_db.is_finite() {
        settings.preamp_db.clamp(MIN_PREAMP_DB, MAX_PREAMP_DB)
    } else {
        0.0
    };
    let peak = peak_response_db(&out_filters[..count], sample_rate) + preamp;
    let headroom_db = peak.max(0.0);
    let gain = 10.0_f64.powf((preamp - headroom_db) / 20.0);
    (count, gain, headroom_db)
}

pub fn peak_response_db(filters: &[Biquad], sample_rate: u32) -> f64 {
    if filters.is_empty() || sample_rate == 0 {
        return 0.0;
    }
    let top = 22_000.0_f64.min(0.49 * f64::from(sample_rate));
    if top <= 15.0 {
        return 0.0;
    }
    let mut peak = f64::NEG_INFINITY;
    const POINTS: usize = 384;
    for p in 0..=(POINTS + BAND_COUNT) {
        let hz = if p <= POINTS {
            15.0 * (top / 15.0).powf(p as f64 / POINTS as f64)
        } else {
            BANDS_HZ[p - POINTS - 1]
        };
        if hz > top {
            continue;
        }
        let mut mag = 1.0_f64;
        for f in filters {
            mag *= f.magnitude(hz, sample_rate);
        }
        peak = peak.max(20.0 * mag.log10());
    }
    if peak.is_finite() { peak } else { 0.0 }
}

pub fn response_db(filters: &[Biquad], linear_gain: f64, hz: f64, sample_rate: u32) -> f64 {
    let mut mag = linear_gain;
    for f in filters {
        mag *= f.magnitude(hz, sample_rate);
    }
    20.0 * mag.log10()
}

struct FilterChain {
    filters: [Biquad; BAND_COUNT],
    state: Vec<f64>,
    channels: usize,
    count: usize,
    gain: f64,
}

impl FilterChain {
    fn new(channels: usize) -> Self {
        let ch = channels.max(1);
        Self {
            filters: [Biquad::IDENTITY; BAND_COUNT],
            state: vec![0.0; BAND_COUNT * ch * 2],
            channels: ch,
            count: 0,
            gain: 1.0,
        }
    }

    fn is_identity(&self) -> bool {
        self.count == 0 && (self.gain - 1.0).abs() < 1e-12
    }

    fn design(&mut self, settings: &EqualizerSettings, sample_rate: u32, from: Option<&FilterChain>) {
        if !settings.is_active() {
            self.count = 0;
            self.gain = 1.0;
        } else {
            let (count, gain, _) = design_equalizer(settings, sample_rate, &mut self.filters);
            self.count = count;
            self.gain = gain;
        }

        if let Some(prev) = from {
            if prev.count == self.count && prev.state.len() == self.state.len() {
                self.state.copy_from_slice(&prev.state);
                return;
            }
        }
        self.state.fill(0.0);
    }

    fn same_as(&self, other: &FilterChain) -> bool {
        if self.count != other.count || (self.gain - other.gain).abs() > 1e-12 {
            return false;
        }
        self.filters[..self.count] == other.filters[..other.count]
    }

    #[inline]
    fn run(&mut self, x: f64, channel: usize) -> f64 {
        let mut y = x * self.gain;
        let mut s = channel * BAND_COUNT * 2;
        for f in 0..self.count {
            let q = self.filters[f];
            let input = y;
            y = q.b0 * input + self.state[s];
            self.state[s] = q.b1 * input - q.a1 * y + self.state[s + 1];
            self.state[s + 1] = q.b2 * input - q.a2 * y;
            s += 2;
        }
        y
    }

    fn reset(&mut self) {
        self.state.fill(0.0);
    }

    /// Zeroes subnormal tail states so silence never degrades into slow denormal arithmetic.
    fn flush_denormals(&mut self) {
        for v in &mut self.state {
            if v.abs() < 1e-30 {
                *v = 0.0;
            }
        }
    }
}

/// Real-time 10-band graphic equalizer processor for the audio callback thread.
/// - Off or flat: pure bit-exact bypass (0 samples touched).
/// - Live settings changes crossfade smoothly over 20 ms with zero clicks or stream reopen.
pub struct EqualizerProcessor {
    active: FilterChain,
    next: FilterChain,
    format: PcmFormat,
    fade_frames: usize,
    fade_step: Option<usize>,
    pending_settings: Option<EqualizerSettings>,
}

impl EqualizerProcessor {
    pub fn new(format: PcmFormat, initial: &EqualizerSettings) -> Self {
        let ch = (format.channels as usize).max(1);
        let mut active = FilterChain::new(ch);
        let next = FilterChain::new(ch);
        active.design(initial, format.sample_rate, None);
        let fade_frames = ((u64::from(format.sample_rate.max(1)) * u64::from(FADE_MILLISECONDS))
            / 1000)
            .max(1) as usize;
        Self {
            active,
            next,
            format,
            fade_frames,
            fade_step: None,
            pending_settings: None,
        }
    }

    pub fn reformat(&mut self, format: PcmFormat, current: &EqualizerSettings) {
        if self.format == format && self.active.channels == (format.channels as usize).max(1) {
            return;
        }
        let ch = (format.channels as usize).max(1);
        self.format = format;
        self.fade_frames = ((u64::from(format.sample_rate.max(1)) * u64::from(FADE_MILLISECONDS))
            / 1000)
            .max(1) as usize;
        self.active = FilterChain::new(ch);
        self.next = FilterChain::new(ch);
        self.active.design(current, format.sample_rate, None);
        self.fade_step = None;
        self.pending_settings = None;
    }

    /// Queues a live EQ settings update; smoothly crossfades over 20 ms without clicking.
    pub fn update_settings(&mut self, settings: &EqualizerSettings) {
        if self.fade_step.is_some() {
            self.pending_settings = Some(settings.clone());
            return;
        }
        self.start_fade_to(settings);
    }

    fn start_fade_to(&mut self, settings: &EqualizerSettings) {
        self.next
            .design(settings, self.format.sample_rate, Some(&self.active));
        if !self.next.same_as(&self.active) {
            self.fade_step = Some(0);
        }
    }

    pub fn process_in_place(&mut self, samples: &mut [f32]) {
        if self.fade_step.is_none() && self.active.is_identity() {
            return; // Bit-exact bypass
        }

        let channels = self.active.channels;
        let mut broken = false;
        let mut i = 0usize;
        while i + channels <= samples.len() {
            let fading = self.fade_step;
            let mix = fading.map_or(1.0, |step| (step + 1) as f64 / self.fade_frames as f64);

            for c in 0..channels {
                let x = f64::from(samples[i + c]);
                let mut y = self.active.run(x, c);
                if fading.is_some() {
                    let y_next = self.next.run(x, c);
                    y += (y_next - y) * mix;
                }
                if !y.is_finite() {
                    y = 0.0;
                    broken = true;
                }
                samples[i + c] = y as f32;
            }

            if let Some(step) = self.fade_step {
                let next_step = step + 1;
                if next_step >= self.fade_frames {
                    std::mem::swap(&mut self.active, &mut self.next);
                    self.fade_step = None;
                    if let Some(pending) = self.pending_settings.take() {
                        self.start_fade_to(&pending);
                    }
                } else {
                    self.fade_step = Some(next_step);
                }
            }

            i += channels;
        }

        if broken {
            self.active.reset();
            self.next.reset();
        } else {
            self.active.flush_denormals();
            if self.fade_step.is_some() {
                self.next.flush_denormals();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn equalizer_bypass_is_bit_exact_when_off_or_flat() {
        let fmt = PcmFormat::new(48_000, 2, 24);
        let original = vec![0.123456_f32, -0.654321, 0.99999, -0.000123];

        // Off with boosted bands -> bit-exact unchanged
        let off = EqualizerSettings {
            enabled: false,
            gains: find_builtin_preset("bass-boost").unwrap().gains,
            preamp_db: 3.0,
            preset: Some("bass-boost".into()),
        };
        let mut proc = EqualizerProcessor::new(fmt, &off);
        let mut buf = original.clone();
        proc.process_in_place(&mut buf);
        assert_eq!(buf, original);

        // Enabled but Flat (all 0 dB) -> bit-exact unchanged
        let flat = EqualizerSettings {
            enabled: true,
            gains: [0.0; BAND_COUNT],
            preamp_db: 0.0,
            preset: Some("flat".into()),
        };
        let mut proc_flat = EqualizerProcessor::new(fmt, &flat);
        let mut buf2 = original.clone();
        proc_flat.process_in_place(&mut buf2);
        assert_eq!(buf2, original);
    }

    #[test]
    fn equalizer_design_applies_clip_safe_headroom_and_matches_target_shape() {
        let bass = EqualizerSettings {
            enabled: true,
            gains: find_builtin_preset("bass-boost").unwrap().gains,
            preamp_db: 0.0,
            preset: Some("bass-boost".into()),
        };
        let mut filters = [Biquad::IDENTITY; BAND_COUNT];
        let (count, gain, headroom) = design_equalizer(&bass, 48_000, &mut filters);
        assert_eq!(count, 4); // only first 4 bands are non-zero in bass-boost
        assert!(headroom >= 6.0, "expected >= 6 dB headroom, got {headroom}");

        // Peak response across audible range must never exceed +0.05 dB
        let resp_31 = response_db(&filters[..count], gain, 31.25, 48_000);
        let resp_1k = response_db(&filters[..count], gain, 1000.0, 48_000);
        assert!(resp_31 <= 0.05, "31 Hz response exceeded 0 dB: {resp_31}");
        assert!(
            resp_31 - resp_1k > 5.0,
            "expected bass boost relative to 1 kHz, got 31Hz={resp_31} vs 1kHz={resp_1k}"
        );

        // Nyquist safety: at 22050 Hz, 16 kHz band (> 0.45 * 22050 = 9922 Hz) is omitted
        let all_boost = EqualizerSettings {
            enabled: true,
            gains: [3.0; BAND_COUNT],
            preamp_db: 0.0,
            preset: None,
        };
        let (low_sr_count, _, _) = design_equalizer(&all_boost, 22_050, &mut filters);
        assert_eq!(low_sr_count, 9);
    }

    #[test]
    fn live_equalizer_change_crossfades_without_clicks_and_recovers_from_nan() {
        let fmt = PcmFormat::new(48_000, 2, 24);
        let mut proc = EqualizerProcessor::new(fmt, &EqualizerSettings::default());

        // Generate 100 Hz sine wave
        let frames = 2400; // 50 ms
        let mut buf = Vec::with_capacity(frames * 2);
        for n in 0..frames {
            let s = (2.0 * std::f32::consts::PI * 100.0 * n as f32 / 48_000.0).sin() * 0.5;
            buf.push(s);
            buf.push(s);
        }

        // Switch live to Vocal preset (cuts bass, boosts mid)
        let vocal = EqualizerSettings {
            enabled: true,
            gains: find_builtin_preset("vocal").unwrap().gains,
            preamp_db: 0.0,
            preset: Some("vocal".into()),
        };
        proc.update_settings(&vocal);
        proc.process_in_place(&mut buf);

        // No huge sample-to-sample step jump during 20 ms crossfade
        let mut max_step = 0.0_f32;
        for f in 1..frames {
            let step = (buf[f * 2] - buf[(f - 1) * 2]).abs();
            if step > max_step {
                max_step = step;
            }
        }
        assert!(max_step < 0.03, "unexpected click step: {max_step}");

        // Non-finite input is sanitized cleanly to 0.0 without poisoning subsequent output
        let mut corrupt = vec![f32::NAN, f32::INFINITY, 0.25, -0.25];
        proc.process_in_place(&mut corrupt);
        assert!(corrupt.iter().all(|s| s.is_finite()));
        assert_eq!(corrupt[0], 0.0);
        assert_eq!(corrupt[1], 0.0);
    }

    #[test]
    fn all_builtin_presets_are_valid_and_lookup_normalizes_names() {
        assert_eq!(BUILTIN_PRESETS.len(), 11);
        for p in BUILTIN_PRESETS {
            assert!(!p.id.is_empty());
            assert!(!p.label.is_empty());
            assert!(
                p.gains
                    .iter()
                    .all(|&g| g.is_finite() && (MIN_GAIN_DB..=MAX_GAIN_DB).contains(&g)),
                "preset {} has out-of-range gain",
                p.id
            );
            assert_eq!(find_builtin_preset(p.id).unwrap().id, p.id);
            assert_eq!(matching_builtin_preset(&p.gains).unwrap().id, p.id);
        }

        // Case, spaces, and underscores normalize cleanly
        assert_eq!(find_builtin_preset("Bass Boost").unwrap().id, "bass-boost");
        assert_eq!(find_builtin_preset("TREBLE_BOOST").unwrap().id, "treble-boost");
        assert!(find_builtin_preset("nonexistent-preset").is_none());

        // Custom curve displays "Custom"
        let custom = EqualizerSettings {
            enabled: true,
            gains: [2.5, -1.5, 0.0, 3.0, 0.0, 0.0, -2.0, 0.0, 1.0, 0.5],
            preamp_db: 0.0,
            preset: None,
        };
        assert!(matching_builtin_preset(&custom.gains).is_none());
        assert_eq!(custom.display_preset_label(), "Custom");
    }

    #[test]
    fn equalizer_boosts_and_cuts_target_sine_frequency_with_channel_isolation() {
        let sr = 48_000u32;
        let fmt = PcmFormat::new(sr, 2, 24);
        let frames = 9_600usize; // 200 ms so biquad settles well into steady state
        let settle = 2_400usize; // skip first 50 ms transient

        // Left channel: 62.5 Hz (band 1), Right channel: 4000 Hz (band 7)
        let make_stereo_tones = || {
            let mut buf = Vec::with_capacity(frames * 2);
            for n in 0..frames {
                let t = n as f32 / sr as f32;
                buf.push((2.0 * std::f32::consts::PI * 62.5 * t).sin() * 0.5);
                buf.push((2.0 * std::f32::consts::PI * 4000.0 * t).sin() * 0.5);
            }
            buf
        };
        let rms = |buf: &[f32], ch: usize| -> f64 {
            let mut sum = 0.0_f64;
            let mut count = 0usize;
            for f in settle..frames {
                let v = f64::from(buf[f * 2 + ch]);
                sum += v * v;
                count += 1;
            }
            (sum / count as f64).sqrt()
        };

        // +12 dB boost on 62.5 Hz (band 1): headroom brings 62.5 Hz to ~0 dB and 4 kHz down ~-12 dB
        let mut boost_gains = [0.0; BAND_COUNT];
        boost_gains[1] = 12.0;
        let boost_eq = EqualizerSettings {
            enabled: true,
            gains: boost_gains,
            preamp_db: 0.0,
            preset: None,
        };
        let mut buf_boost = make_stereo_tones();
        EqualizerProcessor::new(fmt, &boost_eq).process_in_place(&mut buf_boost);
        let diff_boost_db = 20.0 * (rms(&buf_boost, 0) / rms(&buf_boost, 1)).log10();
        assert!(
            (diff_boost_db - 12.0).abs() < 0.5,
            "expected ~+12 dB boost at 62.5 Hz vs 4 kHz, got {diff_boost_db:.2} dB"
        );

        // -12 dB cut on 62.5 Hz (band 1): 0 dB headroom, 62.5 Hz attenuated by ~-12 dB relative to 4 kHz
        let mut cut_gains = [0.0; BAND_COUNT];
        cut_gains[1] = -12.0;
        let cut_eq = EqualizerSettings {
            enabled: true,
            gains: cut_gains,
            preamp_db: 0.0,
            preset: None,
        };
        let mut buf_cut = make_stereo_tones();
        EqualizerProcessor::new(fmt, &cut_eq).process_in_place(&mut buf_cut);
        let diff_cut_db = 20.0 * (rms(&buf_cut, 0) / rms(&buf_cut, 1)).log10();
        assert!(
            (diff_cut_db - (-12.0)).abs() < 0.5,
            "expected ~-12 dB cut at 62.5 Hz vs 4 kHz, got {diff_cut_db:.2} dB"
        );

        // Channel isolation: signal only on L must leave R identically 0.0
        let mut mono_l = vec![0.0_f32; frames * 2];
        for n in 0..frames {
            mono_l[n * 2] = (2.0 * std::f32::consts::PI * 62.5 * n as f32 / sr as f32).sin() * 0.5;
        }
        EqualizerProcessor::new(fmt, &boost_eq).process_in_place(&mut mono_l);
        assert!((0..frames).all(|f| mono_l[f * 2 + 1] == 0.0));
    }

    #[test]
    fn preamp_clamping_sanitization_and_settings_roundtrip() {
        // Negative preamp alone IS active and attenuates cleanly
        let neg_preamp = EqualizerSettings {
            enabled: true,
            gains: [0.0; BAND_COUNT],
            preamp_db: -6.0206,
            preset: Some("flat".into()),
        };
        assert!(neg_preamp.is_active());
        let mut buf = vec![0.5_f32; 64];
        EqualizerProcessor::new(PcmFormat::new(48_000, 2, 24), &neg_preamp).process_in_place(&mut buf);
        assert!(buf.iter().all(|&s| (s - 0.25).abs() < 1e-3));

        // Positive preamp on an all-cut curve brings peaks up to, never past, 0 dB
        let cut_with_preamp = EqualizerSettings {
            enabled: true,
            gains: [-6.0; BAND_COUNT],
            preamp_db: 12.0,
            preset: None,
        };
        let mut filters = [Biquad::IDENTITY; BAND_COUNT];
        let (count, gain, headroom) = design_equalizer(&cut_with_preamp, 48_000, &mut filters);
        assert!(headroom > 0.0);
        for &hz in &BANDS_HZ {
            assert!(response_db(&filters[..count], gain, hz, 48_000) <= 0.05);
        }

        // Clamping sanitizes NaN, Inf, and out-of-range values
        let dirty = EqualizerSettings {
            enabled: true,
            gains: [f64::NAN, f64::INFINITY, -99.0, 99.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            preamp_db: f64::NEG_INFINITY,
            preset: Some("  Rock  ".into()),
        }
        .clamped();
        assert_eq!(dirty.gains[0], 0.0);
        assert_eq!(dirty.gains[1], 0.0);

        // User presets save, lookup, reject built-in names, and delete cleanly
        let mut user_app = AppSettings::default();
        let custom_gains = [4.0, 2.0, 0.0, -1.0, 0.0, 1.5, 2.5, 3.0, 1.0, 0.0];
        let saved_key = save_user_preset(&mut user_app, "My Headphones", &custom_gains).unwrap();
        assert_eq!(saved_key, "my-headphones");
        let (found_name, found_gains) = find_any_preset(&user_app, "my headphones").unwrap();
        assert_eq!(found_name, "my-headphones");
        assert_eq!(found_gains, custom_gains);
        assert!(save_user_preset(&mut user_app, "rock", &custom_gains).is_err());
        assert!(delete_user_preset(&mut user_app, "rock").is_err());
        assert!(delete_user_preset(&mut user_app, "My Headphones").unwrap());
        assert!(find_any_preset(&user_app, "my-headphones").is_none());
        assert_eq!(dirty.gains[2], MIN_GAIN_DB);
        assert_eq!(dirty.gains[3], MAX_GAIN_DB);
        assert_eq!(dirty.preamp_db, 0.0);
        assert_eq!(dirty.preset.as_deref(), Some("rock"));

        // AppSettings roundtrip + malformed gains length fallback
        let mut app = AppSettings::default();
        dirty.apply_to_app_settings(&mut app);
        let loaded = EqualizerSettings::from_app_settings(&app);
        assert_eq!(loaded, dirty);

        app.equalizer_gains = Some(vec![1.0, 2.0]); // wrong length -> falls back to flat
        let fallback = EqualizerSettings::from_app_settings(&app);
        assert_eq!(fallback.gains, [0.0; BAND_COUNT]);
    }

    #[test]
    fn queued_mid_fade_update_and_reformat_complete_cleanly() {
        let fmt48 = PcmFormat::new(48_000, 2, 24);
        let mut proc = EqualizerProcessor::new(fmt48, &EqualizerSettings::default());

        let rock = EqualizerSettings {
            enabled: true,
            gains: find_builtin_preset("rock").unwrap().gains,
            preamp_db: 0.0,
            preset: Some("rock".into()),
        };
        let off = EqualizerSettings::default();

        // Start fade to Rock, process only 5 ms (mid-fade), then queue OFF mid-fade
        proc.update_settings(&rock);
        let mut chunk1 = vec![0.4_f32; 240 * 2];
        proc.process_in_place(&mut chunk1);
        proc.update_settings(&off);

        // Process 60 ms -> first fade completes, pending OFF fades in and returns to bit-exact 0.4!
        let mut chunk2 = vec![0.4_f32; 2880 * 2];
        proc.process_in_place(&mut chunk2);
        let mut after = vec![0.4_f32; 64];
        proc.process_in_place(&mut after);
        assert!(after.iter().all(|&s| (s - 0.4).abs() < 1e-6));

        // Reformat to 96 kHz mono and apply vocal preset cleanly
        let vocal = EqualizerSettings {
            enabled: true,
            gains: find_builtin_preset("vocal").unwrap().gains,
            preamp_db: 0.0,
            preset: Some("vocal".into()),
        };
        proc.reformat(PcmFormat::new(96_000, 1, 24), &vocal);
        let mut mono = vec![0.3_f32; 256];
        proc.process_in_place(&mut mono);
        assert!(mono.iter().all(|s| s.is_finite()));
    }

    #[test]
    fn user_presets_list_match_format_and_protect_builtins() {
        let mut app = AppSettings::default();
        let warm = [3.5, 2.5, 1.5, 0.5, 0.0, -0.5, -1.0, -1.5, -2.0, -2.5];

        // Built-in names cannot be overwritten or deleted
        assert!(save_user_preset(&mut app, "Rock", &warm).is_err());
        assert!(save_user_preset(&mut app, "  ", &warm).is_err());
        assert!(delete_user_preset(&mut app, "flat").is_err());

        let saved_key = save_user_preset(&mut app, "Late Night", &warm).unwrap();
        assert_eq!(saved_key, "late-night");
        assert_eq!(format_preset_label(&saved_key), "Late Night");
        assert_eq!(format_preset_label("bass-boost"), "Bass boost");

        let listed = list_user_presets(&app);
        assert_eq!(listed, vec![("late-night".to_string(), warm)]);
        assert_eq!(matching_any_preset(&app, &warm).as_deref(), Some("late-night"));

        let eq = EqualizerSettings {
            enabled: true,
            gains: warm,
            preamp_db: 0.0,
            preset: Some("late-night".into()),
        };
        assert_eq!(eq.display_preset_label_with_settings(&app), "Late Night");

        assert!(delete_user_preset(&mut app, "Late Night").unwrap());
        assert!(list_user_presets(&app).is_empty());
        assert_eq!(eq.display_preset_label_with_settings(&app), "Custom");
    }
}
