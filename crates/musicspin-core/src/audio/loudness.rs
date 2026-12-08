use std::path::Path;

use crate::audio::decoder::SymphoniaDecoder;
use crate::audio::normalization::REPLAYGAIN_REFERENCE_LUFS;
use crate::{Error, Result};

/// Measured ITU-R BS.1770-4 / EBU R128 loudness and sample peak for an audio track.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LoudnessResult {
    pub integrated_lufs: f64,
    pub track_gain_db: f64,
    pub track_peak: f64,
}

#[derive(Debug, Clone, Copy)]
struct Filter2 {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    z1: f64,
    z2: f64,
}

impl Filter2 {
    fn new(b0: f64, b1: f64, b2: f64, a1: f64, a2: f64) -> Self {
        Self {
            b0,
            b1,
            b2,
            a1,
            a2,
            z1: 0.0,
            z2: 0.0,
        }
    }

    #[inline]
    fn process(&mut self, x: f64) -> f64 {
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        y
    }

    /// ITU-R BS.1770-4 Stage 1 K-weighting pre-filter (high-shelf, generalized to any sample rate).
    fn k_weight_shelf(sample_rate: f64) -> Self {
        let f0 = 1681.974450955533_f64;
        let g_db = 3.999843853973347_f64;
        let q = 0.7071752369554196_f64;
        let k = (std::f64::consts::PI * f0 / sample_rate).tan();
        let vh = 10.0_f64.powf(g_db / 20.0);
        let vb = vh.powf(0.4996667741545416);
        let a0 = 1.0 + k / q + k * k;
        let b0 = (vh + vb * k / q + k * k) / a0;
        let b1 = 2.0 * (k * k - vh) / a0;
        let b2 = (vh - vb * k / q + k * k) / a0;
        let a1 = 2.0 * (k * k - 1.0) / a0;
        let a2 = (1.0 - k / q + k * k) / a0;
        Self::new(b0, b1, b2, a1, a2)
    }

    /// ITU-R BS.1770-4 Stage 2 RLB high-pass filter (generalized to any sample rate).
    fn k_weight_highpass(sample_rate: f64) -> Self {
        let f0 = 38.13547087602444_f64;
        let q = 0.5003270373238773_f64;
        let k = (std::f64::consts::PI * f0 / sample_rate).tan();
        let a0 = 1.0 + k / q + k * k;
        let b0 = 1.0 / a0;
        let b1 = -2.0 / a0;
        let b2 = 1.0 / a0;
        let a1 = 2.0 * (k * k - 1.0) / a0;
        let a2 = (1.0 - k / q + k * k) / a0;
        Self::new(b0, b1, b2, a1, a2)
    }
}

/// Streaming ITU-R BS.1770-4 / EBU R128 integrated loudness & sample peak analyzer.
pub struct R128Analyzer {
    channels: usize,
    shelf: Vec<Filter2>,
    highpass: Vec<Filter2>,
    hop_frames: usize,
    current_hop_frames: usize,
    current_hop_sq: Vec<f64>,
    /// Ring of last 4 100ms hop mean-squares (forming 400ms gating blocks with 75% overlap).
    recent_hops: [Vec<f64>; 4],
    hop_count: usize,
    block_powers: Vec<f64>,
    peak: f64,
}

impl R128Analyzer {
    pub fn new(sample_rate: u32, channels: usize) -> Result<Self> {
        if sample_rate == 0 || channels == 0 {
            return Err(Error::InvalidArgument(
                "sample_rate and channels must be non-zero".into(),
            ));
        }
        let sr = sample_rate as f64;
        let hop_frames = ((sr * 0.1).round() as usize).max(1);
        let shelf = (0..channels).map(|_| Filter2::k_weight_shelf(sr)).collect();
        let highpass = (0..channels)
            .map(|_| Filter2::k_weight_highpass(sr))
            .collect();
        let recent_hops = std::array::from_fn(|_| vec![0.0; channels]);
        Ok(Self {
            channels,
            shelf,
            highpass,
            hop_frames,
            current_hop_frames: 0,
            current_hop_sq: vec![0.0; channels],
            recent_hops,
            hop_count: 0,
            block_powers: Vec::new(),
            peak: 0.0,
        })
    }

    /// Feeds interleaved `f32` PCM samples into the analyzer.
    pub fn process_interleaved(&mut self, samples: &[f32]) {
        let ch = self.channels;
        for frame in samples.chunks_exact(ch) {
            for (c, &s) in frame.iter().enumerate() {
                let x = f64::from(s);
                if !x.is_finite() {
                    continue;
                }
                let abs = x.abs();
                if abs > self.peak {
                    self.peak = abs;
                }
                let y = self.highpass[c].process(self.shelf[c].process(x));
                self.current_hop_sq[c] += y * y;
            }
            self.current_hop_frames += 1;
            if self.current_hop_frames >= self.hop_frames {
                self.finish_hop();
            }
        }
    }

    fn channel_weight(&self, c: usize) -> f64 {
        // BS.1770-4 channel weights: L/R/C = 1.0, LFE (idx 3 in 5.1) = 0.0, surrounds = 1.41
        if self.channels <= 3 {
            1.0
        } else {
            match c {
                0..=2 => 1.0,
                3 => 0.0,
                4 | 5 => 1.41,
                _ => 1.0,
            }
        }
    }

    fn finish_hop(&mut self) {
        let denom = self.current_hop_frames.max(1) as f64;
        let slot = self.hop_count % 4;
        for c in 0..self.channels {
            self.recent_hops[slot][c] = self.current_hop_sq[c] / denom;
            self.current_hop_sq[c] = 0.0;
        }
        self.current_hop_frames = 0;
        self.hop_count += 1;

        if self.hop_count >= 4 {
            let mut power = 0.0_f64;
            for c in 0..self.channels {
                let w = self.channel_weight(c);
                if w == 0.0 {
                    continue;
                }
                let mean_400ms = (self.recent_hops[0][c]
                    + self.recent_hops[1][c]
                    + self.recent_hops[2][c]
                    + self.recent_hops[3][c])
                    * 0.25;
                power += w * mean_400ms;
            }
            self.block_powers.push(power);
        }
    }

    /// Finalizes EBU R128 integrated loudness (LUFS) with -70 LUFS absolute gate and
    /// -10 LU relative gate, returning `None` if the signal is silent/below threshold.
    pub fn finish(mut self) -> Option<LoudnessResult> {
        if self.block_powers.is_empty() && self.current_hop_frames > 0 {
            // Very short clips (< 400 ms): compute single-block ungated estimate.
            let denom = self.current_hop_frames as f64;
            let mut power = 0.0_f64;
            for c in 0..self.channels {
                power += self.channel_weight(c) * (self.current_hop_sq[c] / denom);
            }
            self.block_powers.push(power);
        }

        // 1. Absolute gate: -70 LUFS => power > 10^((-70 + 0.691) / 10)
        let abs_thresh = 10.0_f64.powf((-70.0 + 0.691) / 10.0);
        let abs_gated: Vec<f64> = self
            .block_powers
            .iter()
            .copied()
            .filter(|&p| p > abs_thresh)
            .collect();
        if abs_gated.is_empty() {
            return None;
        }

        let mean_abs: f64 = abs_gated.iter().sum::<f64>() / abs_gated.len() as f64;
        let ungated_lufs = -0.691 + 10.0 * mean_abs.log10();

        // 2. Relative gate: ungated_lufs - 10 LU
        let rel_thresh = 10.0_f64.powf(((ungated_lufs - 10.0) + 0.691) / 10.0);
        let rel_gated: Vec<f64> = abs_gated
            .into_iter()
            .filter(|&p| p > rel_thresh)
            .collect();
        if rel_gated.is_empty() {
            return None;
        }

        let mean_rel: f64 = rel_gated.iter().sum::<f64>() / rel_gated.len() as f64;
        let integrated_lufs = -0.691 + 10.0 * mean_rel.log10();
        if !integrated_lufs.is_finite() {
            return None;
        }

        let track_gain_db = REPLAYGAIN_REFERENCE_LUFS - integrated_lufs;
        Some(LoudnessResult {
            integrated_lufs,
            track_gain_db,
            track_peak: self.peak,
        })
    }
}

/// Decodes an audio file via Symphonia and measures its EBU R128 loudness & peak.
pub fn measure_file_loudness(path: &Path) -> Result<LoudnessResult> {
    let mut decoder = SymphoniaDecoder::open(path)?;
    let fmt = decoder.format();
    let mut analyzer = R128Analyzer::new(fmt.sample_rate, fmt.channels as usize)?;
    let mut buf = Vec::with_capacity(8192);
    loop {
        buf.clear();
        let n = decoder.read_packet(&mut buf)?;
        if n == 0 {
            break;
        }
        analyzer.process_interleaved(&buf);
    }
    analyzer
        .finish()
        .ok_or_else(|| Error::Audio("track is silent or below -70 LUFS gating threshold".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn generate_stereo_sine(sample_rate: u32, freq_hz: f64, amplitude: f32, seconds: f64) -> Vec<f32> {
        let frames = (sample_rate as f64 * seconds) as usize;
        let mut out = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let s = (2.0 * std::f64::consts::PI * freq_hz * i as f64 / sample_rate as f64).sin() as f32
                * amplitude;
            out.push(s);
            out.push(s);
        }
        out
    }

    fn write_sine_wav(path: &Path, sample_rate: u32, amplitude: f32, seconds: f64) {
        let samples = generate_stereo_sine(sample_rate, 1000.0, amplitude, seconds);
        let data_size = (samples.len() * 2) as u32;
        let mut buf = Vec::with_capacity((44 + data_size) as usize);
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&(36 + data_size).to_le_bytes());
        buf.extend_from_slice(b"WAVEfmt ");
        buf.extend_from_slice(&16u32.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.extend_from_slice(&2u16.to_le_bytes());
        buf.extend_from_slice(&sample_rate.to_le_bytes());
        buf.extend_from_slice(&(sample_rate * 4).to_le_bytes());
        buf.extend_from_slice(&4u16.to_le_bytes());
        buf.extend_from_slice(&16u16.to_le_bytes());
        buf.extend_from_slice(b"data");
        buf.extend_from_slice(&data_size.to_le_bytes());
        for s in samples {
            let v = (s.clamp(-1.0, 1.0) * 32767.0).round() as i16;
            buf.extend_from_slice(&v.to_le_bytes());
        }
        std::fs::write(path, buf).unwrap();
    }

    #[test]
    fn r128_measures_stereo_sine_reference_level_relative_delta_and_rejects_silence() {
        // Stereo 1 kHz sine at -20 dBFS peak (amplitude = 0.1):
        // Stereo sum of two channels with RMS = amplitude/sqrt(2) each => mean_sq_sum = 2 * (0.1^2 / 2) = 0.01 => -20 dB
        // Plus BS.1770 -0.691 offset & ~+0.7 dB K-weighting at 1 kHz => ~ -20.0 LUFS!
        let mut a1 = R128Analyzer::new(48_000, 2).unwrap();
        let sine_20 = generate_stereo_sine(48_000, 1000.0, 0.1, 1.2);
        a1.process_interleaved(&sine_20);
        let res1 = a1.finish().expect("should measure non-silent sine");
        assert!(
            (res1.integrated_lufs - (-20.0)).abs() < 0.5,
            "expected ~-20.0 LUFS, got {:.2}",
            res1.integrated_lufs
        );
        assert!((res1.track_peak - 0.1).abs() < 1e-3);
        assert!((res1.track_gain_db - (-18.0 - res1.integrated_lufs)).abs() < 1e-6);

        // 12 dB louder signal (amplitude ~0.3981) must measure exactly +12.0 LU higher
        let mut a2 = R128Analyzer::new(44_100, 2).unwrap();
        let amp_louder = 0.1 * 10.0_f32.powf(12.0 / 20.0);
        let sine_louder = generate_stereo_sine(44_100, 1000.0, amp_louder, 1.2);
        a2.process_interleaved(&sine_louder);
        let res2 = a2.finish().unwrap();
        let delta = res2.integrated_lufs - res1.integrated_lufs;
        assert!(
            (delta - 12.0).abs() < 0.25,
            "expected +12.0 LU delta, got {delta:.3}"
        );

        // Pure silence returns None (gated out cleanly)
        let mut silent = R128Analyzer::new(48_000, 2).unwrap();
        silent.process_interleaved(&vec![0.0; 48_000 * 2]);
        assert!(silent.finish().is_none());

        // Zero sample rate / channels rejected
        assert!(R128Analyzer::new(0, 2).is_err());
        assert!(R128Analyzer::new(48_000, 0).is_err());
    }

    #[test]
    fn measure_file_loudness_decodes_wav_and_computes_replaygain() {
        let tmp = tempfile::tempdir().unwrap();
        let wav = tmp.path().join("ref_tone.wav");
        write_sine_wav(&wav, 44_100, 0.25, 1.0);

        let res = measure_file_loudness(&wav).unwrap();
        // amplitude 0.25 (~-12 dBFS) -> ~-12 LUFS -> ReplayGain ~ -6 dB relative to -18 LUFS
        assert!(
            (res.integrated_lufs - (-12.04)).abs() < 0.6,
            "got {:.2} LUFS",
            res.integrated_lufs
        );
        assert!((res.track_peak - 0.25).abs() < 0.01);
        assert!(res.track_gain_db < -4.0 && res.track_gain_db > -8.0);
    }
}
