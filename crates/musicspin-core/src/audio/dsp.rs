use rubato::{
    Resampler as RubatoResampler, SincFixedIn, SincInterpolationParameters, SincInterpolationType,
    WindowFunction,
};

use crate::{Error, Result};

/// Fast deterministic PRNG (xorshift64*) for audio-thread-safe TPDF dithering (zero allocations).
#[derive(Debug, Clone)]
pub struct TpdfDither {
    state: u64,
}

impl Default for TpdfDither {
    fn default() -> Self {
        Self::new(0x9E37_79B9_7F4A_7C15)
    }
}

impl TpdfDither {
    pub fn new(seed: u64) -> Self {
        Self {
            state: if seed == 0 { 1 } else { seed },
        }
    }

    #[inline]
    fn next_unit(&mut self) -> f32 {
        let mut x = self.state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.state = x;
        let val = x.wrapping_mul(0x2545_F491_4F6C_DD1D);
        // 24-bit uniform float in [0.0, 1.0)
        ((val >> 40) as f32) * (1.0 / 16_777_216.0)
    }

    /// Converts an `f32` sample in `[-1.0, 1.0]` to 16-bit signed PCM.
    /// When `apply_dither` is true, applies 1-LSB TPDF dither unless the sample is digital silence
    /// or already an exact 16-bit integer value (matching MusicSpin's bit-perfect dither rule).
    #[inline]
    pub fn f32_to_i16(&mut self, sample: f32, apply_dither: bool) -> i16 {
        if sample == 0.0 {
            return 0;
        }
        let scaled = sample * 32768.0;
        let out = if apply_dither && (scaled - scaled.round()).abs() > 1e-4 {
            let noise = self.next_unit() - self.next_unit();
            (scaled + noise).round()
        } else {
            scaled.round()
        };
        out.clamp(-32768.0, 32767.0) as i16
    }
}

/// Converts an `f32` sample in `[-1.0, 1.0]` to 24-bit signed PCM left-aligned in `i32` (S24_in_32).
#[inline]
pub fn f32_to_i24_in_i32(sample: f32) -> i32 {
    let v = f32_to_i24(sample);
    v << 8
}

/// Converts an `f32` sample in `[-1.0, 1.0]` to a signed 24-bit integer in `[-8388608, 8388607]`.
#[inline]
pub fn f32_to_i24(sample: f32) -> i32 {
    (sample as f64 * 8_388_608.0)
        .round()
        .clamp(-8_388_608.0, 8_388_607.0) as i32
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireSampleFormat {
    S16,
    S24Packed,
    S24In32,
    F32,
}

impl WireSampleFormat {
    pub fn bytes_per_sample(self) -> usize {
        match self {
            Self::S16 => 2,
            Self::S24Packed => 3,
            Self::S24In32 | Self::F32 => 4,
        }
    }
}

/// Encodes interleaved `f32` audio into packed little-endian PCM bytes matching the hardware wire format.
pub fn encode_wire_samples(
    wire: WireSampleFormat,
    samples: &[f32],
    out_bytes: &mut Vec<u8>,
    dither: &mut TpdfDither,
    apply_dither_16: bool,
) {
    out_bytes.clear();
    out_bytes.reserve(samples.len() * wire.bytes_per_sample());
    match wire {
        WireSampleFormat::S16 => {
            for &s in samples {
                out_bytes.extend_from_slice(&dither.f32_to_i16(s, apply_dither_16).to_le_bytes());
            }
        }
        WireSampleFormat::S24Packed => {
            for &s in samples {
                let b = f32_to_i24(s).to_le_bytes();
                out_bytes.extend_from_slice(&b[0..3]);
            }
        }
        WireSampleFormat::S24In32 => {
            for &s in samples {
                out_bytes.extend_from_slice(&f32_to_i24_in_i32(s).to_le_bytes());
            }
        }
        WireSampleFormat::F32 => {
            for &s in samples {
                out_bytes.extend_from_slice(&s.to_le_bytes());
            }
        }
    }
}

/// Computes the aligned WASAPI 100-nanosecond period for a driver-reported buffer frame count.
pub fn aligned_period_hns(buffer_frames: u32, sample_rate: u32) -> i64 {
    ((10_000_000.0 * buffer_frames as f64 / sample_rate.max(1) as f64) + 0.5) as i64
}

/// Applies linear volume gain in-place. Skips multiplication completely when `volume == 1.0`
/// so bit-perfect samples are never touched.
#[inline]
pub fn apply_volume_in_place(samples: &mut [f32], volume: f32) {
    if (volume - 1.0).abs() < f32::EPSILON {
        return;
    }
    if volume <= 0.0 {
        samples.fill(0.0);
        return;
    }
    for s in samples.iter_mut() {
        *s *= volume;
    }
}

/// Converts a linear volume (`0.0..=1.0`) to decibels (`-60.0..=0.0`, or `-inf` at silence).
pub fn linear_to_db(volume: f64) -> f64 {
    if volume <= 0.0 {
        f64::NEG_INFINITY
    } else {
        (20.0 * volume.log10()).clamp(-60.0, 0.0)
    }
}

/// Converts decibels (`-60.0..=0.0`) to linear volume (`0.0..=1.0`). Below `-60 dB` is silence.
pub fn db_to_linear(db: f64) -> f64 {
    if db <= -60.0 {
        0.0
    } else if db >= 0.0 {
        1.0
    } else {
        10.0_f64.powf(db / 20.0)
    }
}

/// High-quality sinc resampler for shared-mode output when source rate != device rate.
/// Completely bypassed (zero overhead, bit-exact) when `in_rate == out_rate`.
pub struct StreamResampler {
    in_rate: u32,
    out_rate: u32,
    channels: usize,
    chunk_frames: usize,
    inner: Option<SincFixedIn<f32>>,
    pending: Vec<Vec<f32>>,
    scratch_out: Vec<Vec<f32>>,
}

impl StreamResampler {
    pub fn new(in_rate: u32, out_rate: u32, channels: usize) -> Result<Self> {
        if in_rate == 0 || out_rate == 0 || channels == 0 {
            return Err(Error::InvalidArgument(
                "resampler rates and channels must be > 0".into(),
            ));
        }
        let chunk_frames = 1024;
        let inner = if in_rate == out_rate {
            None
        } else {
            let params = SincInterpolationParameters {
                sinc_len: 128,
                f_cutoff: 0.95,
                interpolation: SincInterpolationType::Linear,
                oversampling_factor: 128,
                window: WindowFunction::BlackmanHarris2,
            };
            let ratio = out_rate as f64 / in_rate as f64;
            let resampler = SincFixedIn::<f32>::new(ratio, 2.0, params, chunk_frames, channels)
                .map_err(|e| Error::Audio(format!("resampler init failed: {e}")))?;
            Some(resampler)
        };

        let pending = vec![Vec::with_capacity(chunk_frames * 2); channels];
        let scratch_out = vec![Vec::new(); channels];
        Ok(Self {
            in_rate,
            out_rate,
            channels,
            chunk_frames,
            inner,
            pending,
            scratch_out,
        })
    }

    pub fn is_bypass(&self) -> bool {
        self.inner.is_none()
    }

    pub fn in_rate(&self) -> u32 {
        self.in_rate
    }

    pub fn out_rate(&self) -> u32 {
        self.out_rate
    }

    /// Processes interleaved f32 samples and appends resampled interleaved samples to `out`.
    pub fn process_interleaved(&mut self, input: &[f32], out: &mut Vec<f32>) -> Result<()> {
        let Some(resampler) = &mut self.inner else {
            out.extend_from_slice(input);
            return Ok(());
        };

        let frames = input.len() / self.channels;
        for f in 0..frames {
            for ch in 0..self.channels {
                self.pending[ch].push(input[f * self.channels + ch]);
            }
        }

        while self.pending[0].len() >= self.chunk_frames {
            let mut block: Vec<Vec<f32>> = Vec::with_capacity(self.channels);
            for ch in 0..self.channels {
                let tail = self.pending[ch].split_off(self.chunk_frames);
                let head = std::mem::replace(&mut self.pending[ch], tail);
                block.push(head);
            }
            let rendered = resampler
                .process(&block, None)
                .map_err(|e| Error::Audio(format!("resample error: {e}")))?;
            interleave_into(&rendered, out);
        }

        Ok(())
    }

    /// Flushes any remaining partial frame buffer at end-of-stream, trimming rubato's zero-padding
    /// so gapless transitions never introduce extra trailing silence.
    pub fn flush(&mut self, out: &mut Vec<f32>) -> Result<()> {
        let Some(resampler) = &mut self.inner else {
            return Ok(());
        };
        let remaining_in = self.pending[0].len();
        if remaining_in == 0 {
            return Ok(());
        }
        let expected_out = ((remaining_in as f64) * (self.out_rate as f64 / self.in_rate as f64))
            .round() as usize;
        let partial: Vec<&[f32]> = self.pending.iter().map(Vec::as_slice).collect();
        let mut rendered = resampler
            .process_partial(Some(&partial), None)
            .map_err(|e| Error::Audio(format!("resample flush error: {e}")))?;
        for ch in &mut self.pending {
            ch.clear();
        }
        for ch_out in &mut rendered {
            if ch_out.len() > expected_out {
                ch_out.truncate(expected_out);
            }
        }
        self.scratch_out = rendered;
        interleave_into(&self.scratch_out, out);
        Ok(())
    }

    pub fn reset(&mut self) {
        for ch in &mut self.pending {
            ch.clear();
        }
        if let Some(resampler) = &mut self.inner {
            resampler.reset();
        }
    }
}

fn interleave_into(planar: &[Vec<f32>], out: &mut Vec<f32>) {
    if planar.is_empty() {
        return;
    }
    let channels = planar.len();
    let frames = planar[0].len();
    out.reserve(frames * channels);
    for f in 0..frames {
        for ch in planar.iter().take(channels) {
            out.push(ch[f]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_one_is_bit_exact_and_zero_silences() {
        let orig = vec![0.1234567_f32, -0.9876543, 0.0, 1.0 / 32768.0];
        let mut copy = orig.clone();
        apply_volume_in_place(&mut copy, 1.0);
        assert_eq!(copy, orig);

        apply_volume_in_place(&mut copy, 0.5);
        assert!((copy[0] - orig[0] * 0.5).abs() < 1e-6);

        apply_volume_in_place(&mut copy, 0.0);
        assert!(copy.iter().all(|&x| x == 0.0));
    }

    #[test]
    fn dither_preserves_silence_and_exact_16bit_values() {
        let mut d = TpdfDither::default();
        assert_eq!(d.f32_to_i16(0.0, true), 0);
        // Exact 16-bit values remain exact
        for &v in &[1i16, -1, 1024, -16384, 32767, -32768] {
            let f = v as f32 / 32768.0;
            assert_eq!(d.f32_to_i16(f, true), v);
        }
        // 24-bit sub-LSB value dithers cleanly without overflow
        let sub_lsb = 100.5 / 32768.0;
        for _ in 0..100 {
            let q = d.f32_to_i16(sub_lsb, true);
            assert!((99..=102).contains(&q));
        }
    }

    #[test]
    fn i24_in_i32_packing_is_accurate() {
        assert_eq!(f32_to_i24_in_i32(0.0), 0);
        assert_eq!(f32_to_i24_in_i32(0.5), (4_194_304) << 8);
        assert_eq!(f32_to_i24_in_i32(-1.0), (-8_388_608) << 8);
    }

    #[test]
    fn wire_sample_encoders_produce_exact_byte_lengths_and_values() {
        let samples = [0.0_f32, 0.5, -1.0];
        let mut out = Vec::new();
        let mut dither = TpdfDither::default();

        encode_wire_samples(WireSampleFormat::S16, &samples, &mut out, &mut dither, false);
        assert_eq!(out.len(), 6);
        assert_eq!(i16::from_le_bytes([out[0], out[1]]), 0);
        assert_eq!(i16::from_le_bytes([out[2], out[3]]), 16384);
        assert_eq!(i16::from_le_bytes([out[4], out[5]]), -32768);

        encode_wire_samples(WireSampleFormat::S24Packed, &samples, &mut out, &mut dither, false);
        assert_eq!(out.len(), 9);
        assert_eq!(&out[0..3], &[0, 0, 0]);
        assert_eq!(&out[3..6], &4_194_304i32.to_le_bytes()[0..3]);
        assert_eq!(&out[6..9], &(-8_388_608i32).to_le_bytes()[0..3]);

        encode_wire_samples(WireSampleFormat::S24In32, &samples, &mut out, &mut dither, false);
        assert_eq!(out.len(), 12);
        assert_eq!(i32::from_le_bytes([out[4], out[5], out[6], out[7]]), 4_194_304 << 8);

        encode_wire_samples(WireSampleFormat::F32, &samples, &mut out, &mut dither, false);
        assert_eq!(out.len(), 12);
        assert_eq!(f32::from_le_bytes([out[4], out[5], out[6], out[7]]), 0.5);

        assert_eq!(aligned_period_hns(441, 44_100), 100_000);
        assert_eq!(aligned_period_hns(480, 48_000), 100_000);
    }

    #[test]
    fn db_linear_roundtrip_and_bounds() {
        assert_eq!(linear_to_db(1.0), 0.0);
        assert!(linear_to_db(0.0).is_infinite());
        assert_eq!(db_to_linear(0.0), 1.0);
        assert_eq!(db_to_linear(-60.0), 0.0);
        assert_eq!(db_to_linear(-80.0), 0.0);
        let lin = db_to_linear(-12.0);
        assert!((linear_to_db(lin) - (-12.0)).abs() < 1e-6);
    }

    #[test]
    fn resampler_bypasses_matching_rates_and_converts_mismatched_rates() {
        let mut bypass = StreamResampler::new(44_100, 44_100, 2).unwrap();
        assert!(bypass.is_bypass());
        let src = vec![0.25_f32; 200];
        let mut dst = Vec::new();
        bypass.process_interleaved(&src, &mut dst).unwrap();
        assert_eq!(dst, src);

        // 44.1 kHz -> 48 kHz (1 second = 44100 stereo frames -> ~48000 stereo frames)
        let mut up = StreamResampler::new(44_100, 48_000, 2).unwrap();
        assert!(!up.is_bypass());
        let sine: Vec<f32> = (0..44_100)
            .flat_map(|i| {
                let v = (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 44_100.0).sin() * 0.5;
                [v, v]
            })
            .collect();
        let mut out = Vec::new();
        up.process_interleaved(&sine, &mut out).unwrap();
        up.flush(&mut out).unwrap();
        let out_frames = out.len() / 2;
        assert!(
            (out_frames as i64 - 48_000).abs() < 600,
            "expected ~48000 frames, got {out_frames}"
        );

        // Reject invalid parameters
        assert!(StreamResampler::new(0, 48_000, 2).is_err());
        assert!(StreamResampler::new(48_000, 0, 2).is_err());
        assert!(StreamResampler::new(48_000, 48_000, 0).is_err());
    }

    #[test]
    fn tpdf_dither_is_unbiased_bounded_and_clamps_extremes() {
        // Zero seed must still initialize a valid non-zero PRNG state
        let mut zero_seeded = TpdfDither::new(0);
        let sub_lsb = 100.35_f32 / 32768.0;
        let n = 20_000usize;
        let mut sum = 0.0_f64;
        let mut min_v = i16::MAX;
        let mut max_v = i16::MIN;
        for _ in 0..n {
            let q = zero_seeded.f32_to_i16(sub_lsb, true);
            sum += q as f64;
            min_v = min_v.min(q);
            max_v = max_v.max(q);
        }
        let mean = sum / n as f64;
        assert!(
            (mean - 100.35).abs() < 0.05,
            "TPDF dither should be unbiased; expected ~100.35, got {mean}"
        );
        assert!(min_v >= 99 && max_v <= 102, "out-of-bound dither: {min_v}..={max_v}");
        assert!(max_v > min_v, "dither must vary across quantized levels");

        // With dither disabled, rounding is deterministic
        for _ in 0..50 {
            assert_eq!(zero_seeded.f32_to_i16(sub_lsb, false), 100);
        }

        // Clamping at & beyond full scale
        assert_eq!(zero_seeded.f32_to_i16(1.0, true), 32767);
        assert_eq!(zero_seeded.f32_to_i16(-1.0, true), -32768);
        assert_eq!(zero_seeded.f32_to_i16(1.5, true), 32767);
        assert_eq!(zero_seeded.f32_to_i16(-1.5, true), -32768);
    }

    #[test]
    fn i24_and_wire_encoders_handle_full_range_clamping_and_buffer_reuse() {
        assert_eq!(f32_to_i24(-1.0), -8_388_608);
        assert_eq!(f32_to_i24(-1.0 / 8_388_608.0), -1);
        assert_eq!(f32_to_i24(0.0), 0);
        assert_eq!(f32_to_i24(1.0 / 8_388_608.0), 1);
        assert_eq!(f32_to_i24(1.0), 8_388_607);
        assert_eq!(f32_to_i24(2.5), 8_388_607);
        assert_eq!(f32_to_i24(-2.5), -8_388_608);

        let samples = [-1.0_f32, -1.0 / 8_388_608.0, 0.0, 1.0 / 8_388_608.0, 1.0];
        let expected_i24 = [-8_388_608i32, -1, 0, 1, 8_388_607];

        // Pre-fill out buffer with garbage to ensure encode_wire_samples clears it first
        let mut out_packed = vec![0xAAu8; 32];
        let mut out_in32 = vec![0x55u8; 32];
        let mut dither = TpdfDither::default();

        encode_wire_samples(
            WireSampleFormat::S24Packed,
            &samples,
            &mut out_packed,
            &mut dither,
            false,
        );
        encode_wire_samples(
            WireSampleFormat::S24In32,
            &samples,
            &mut out_in32,
            &mut dither,
            false,
        );
        assert_eq!(out_packed.len(), samples.len() * 3);
        assert_eq!(out_in32.len(), samples.len() * 4);

        for (i, &exp) in expected_i24.iter().enumerate() {
            // Sign-extend 24-bit little-endian back to i32
            let b0 = out_packed[i * 3];
            let b1 = out_packed[i * 3 + 1];
            let b2 = out_packed[i * 3 + 2];
            let sign = if (b2 & 0x80) != 0 { 0xFF } else { 0x00 };
            let decoded_packed = i32::from_le_bytes([b0, b1, b2, sign]);
            assert_eq!(decoded_packed, exp);

            // S24In32 low byte must be zero and upper 3 bytes match S24Packed
            assert_eq!(out_in32[i * 4], 0);
            assert_eq!(&out_in32[i * 4 + 1..i * 4 + 4], &[b0, b1, b2]);
        }

        // Empty slice produces empty output
        encode_wire_samples(WireSampleFormat::F32, &[], &mut out_packed, &mut dither, false);
        assert!(out_packed.is_empty());

        // aligned_period_hns rounding & zero-rate guard
        assert_eq!(aligned_period_hns(448, 44_100), 101_587);
        assert_eq!(aligned_period_hns(0, 0), 0);
    }

    #[test]
    fn apply_volume_handles_empty_negative_and_unity_edges() {
        let mut empty: Vec<f32> = Vec::new();
        apply_volume_in_place(&mut empty, 0.5);
        assert!(empty.is_empty());

        let mut buf = vec![0.5, -0.5, 0.25];
        apply_volume_in_place(&mut buf, -0.5);
        assert!(buf.iter().all(|&s| s == 0.0), "negative volume must silence, not invert");

        let exact = vec![0.123456789_f32, -1e-30, 0.0, 1.0];
        let mut copy = exact.clone();
        apply_volume_in_place(&mut copy, 1.0);
        for (a, b) in exact.iter().zip(copy.iter()) {
            assert_eq!(a.to_bits(), b.to_bits());
        }
    }

    #[test]
    fn resampler_matrix_downsample_upsample_mono_reset_and_exact_flush() {
        let make_sine = |rate: u32, frames: usize, ch: usize| -> Vec<f32> {
            (0..frames)
                .flat_map(|i| {
                    let v = (2.0 * std::f32::consts::PI * 440.0 * i as f32 / rate as f32).sin()
                        * 0.5;
                    std::iter::repeat_n(v, ch)
                })
                .collect()
        };

        // 96 kHz -> 48 kHz stereo downsample (0.5 s)
        let mut ds_48 = StreamResampler::new(96_000, 48_000, 2).unwrap();
        let mut out_48 = Vec::new();
        ds_48
            .process_interleaved(&make_sine(96_000, 48_000, 2), &mut out_48)
            .unwrap();
        ds_48.flush(&mut out_48).unwrap();
        let frames_48 = out_48.len() / 2;
        assert!((frames_48 as i64 - 24_000).abs() < 300, "got {frames_48}");
        assert!(out_48.iter().all(|x| x.is_finite()));
        let peak = out_48.iter().fold(0.0_f32, |m, &x| m.max(x.abs()));
        assert!((0.45..=0.55).contains(&peak), "unexpected peak {peak}");

        // 96 kHz -> 44.1 kHz stereo non-integer downsample (0.5 s)
        let mut ds_44 = StreamResampler::new(96_000, 44_100, 2).unwrap();
        let mut out_44 = Vec::new();
        ds_44
            .process_interleaved(&make_sine(96_000, 48_000, 2), &mut out_44)
            .unwrap();
        ds_44.flush(&mut out_44).unwrap();
        let frames_44 = out_44.len() / 2;
        assert!((frames_44 as i64 - 22_050).abs() < 350, "got {frames_44}");
        assert!(out_44.iter().all(|x| x.is_finite()));

        // 44.1 kHz -> 96 kHz mono upsample (0.5 s)
        let mut up_mono = StreamResampler::new(44_100, 96_000, 1).unwrap();
        let mut out_mono = Vec::new();
        up_mono
            .process_interleaved(&make_sine(44_100, 22_050, 1), &mut out_mono)
            .unwrap();
        up_mono.flush(&mut out_mono).unwrap();
        assert!((out_mono.len() as i64 - 48_000).abs() < 600, "got {}", out_mono.len());
        assert!(out_mono.iter().all(|x| x.is_finite()));

        // Partial-chunk flush trimming (300 frames < 1024 chunk_frames) must trim zero-padding
        let mut partial = StreamResampler::new(44_100, 48_000, 2).unwrap();
        let mut out_p = Vec::new();
        partial
            .process_interleaved(&make_sine(44_100, 300, 2), &mut out_p)
            .unwrap();
        assert!(out_p.is_empty(), "fewer than chunk_frames should remain pending");
        partial.flush(&mut out_p).unwrap();
        let expected_trimmed = ((300.0_f64 * 48_000.0 / 44_100.0).round()) as usize;
        assert_eq!(out_p.len() / 2, expected_trimmed);

        // reset() discards pending partial frames cleanly
        let mut out_reset = Vec::new();
        partial
            .process_interleaved(&make_sine(44_100, 250, 2), &mut out_reset)
            .unwrap();
        partial.reset();
        partial.flush(&mut out_reset).unwrap();
        assert!(out_reset.is_empty());
    }
}
