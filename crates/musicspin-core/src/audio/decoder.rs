use std::fs::File;
use std::io::Cursor;
use std::path::Path;

use symphonia::core::audio::{AudioBufferRef, SampleBuffer};
use symphonia::core::codecs::{Decoder, DecoderOptions, CODEC_TYPE_NULL};
use symphonia::core::errors::Error as SymphError;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use symphonia::core::units::Time;

use crate::audio::PcmFormat;
use crate::{Error, Result};

/// Tracks up to 256 MiB are buffered completely in RAM so decoding and seeking
/// perform zero disk I/O or OS read/seek syscalls during playback.
pub const DEFAULT_MAX_IN_MEMORY_BYTES: u64 = 256 * 1024 * 1024;

pub struct SymphoniaDecoder {
    format_reader: Box<dyn FormatReader>,
    decoder: Box<dyn Decoder>,
    track_id: u32,
    pcm_format: PcmFormat,
    duration_seconds: f64,
    total_frames: Option<u64>,
    position_frames: u64,
    skip_frames: u64,
    sample_buf: Option<SampleBuffer<f32>>,
    eof: bool,
    memory_buffered: bool,
}

impl SymphoniaDecoder {
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_with_memory_limit(path, DEFAULT_MAX_IN_MEMORY_BYTES)
    }

    pub fn open_with_memory_limit(path: &Path, max_in_memory_bytes: u64) -> Result<Self> {
        let meta = std::fs::metadata(path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                Error::NotFound(format!("audio file '{}'", path.display()))
            } else {
                Error::Io(e)
            }
        })?;

        let (source, memory_buffered): (Box<dyn MediaSource>, bool) =
            if meta.len() <= max_in_memory_bytes {
                let bytes = std::fs::read(path).map_err(Error::Io)?;
                (Box::new(Cursor::new(bytes)), true)
            } else {
                let file = File::open(path).map_err(Error::Io)?;
                (Box::new(file), false)
            };

        let mss = MediaSourceStream::new(source, Default::default());
        let mut hint = Hint::new();
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            hint.with_extension(ext);
        }

        let probed = symphonia::default::get_probe()
            .format(
                &hint,
                mss,
                &FormatOptions {
                    enable_gapless: true,
                    ..Default::default()
                },
                &MetadataOptions::default(),
            )
            .map_err(|e| Error::Audio(format!("cannot probe '{}': {e}", path.display())))?;

        let format_reader = probed.format;
        let track = format_reader
            .tracks()
            .iter()
            .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
            .ok_or_else(|| Error::Audio(format!("no audio track in '{}'", path.display())))?;

        let track_id = track.id;
        let params = track.codec_params.clone();
        let sample_rate = params
            .sample_rate
            .ok_or_else(|| Error::Audio("missing sample rate".into()))?;
        let channels = params
            .channels
            .map(|c| c.count() as u16)
            .unwrap_or(2)
            .max(1);
        let bits_per_sample = params
            .bits_per_sample
            .or(params.bits_per_coded_sample)
            .unwrap_or(16) as u16;

        let total_frames = params.n_frames;
        let duration_seconds = total_frames
            .map(|n| n as f64 / sample_rate as f64)
            .unwrap_or(0.0);

        let decoder = symphonia::default::get_codecs()
            .make(&params, &DecoderOptions::default())
            .map_err(|e| Error::Audio(format!("unsupported codec in '{}': {e}", path.display())))?;

        Ok(Self {
            format_reader,
            decoder,
            track_id,
            pcm_format: PcmFormat::new(sample_rate, channels, bits_per_sample),
            duration_seconds,
            total_frames,
            position_frames: 0,
            skip_frames: 0,
            sample_buf: None,
            eof: false,
            memory_buffered,
        })
    }

    pub fn is_memory_buffered(&self) -> bool {
        self.memory_buffered
    }

    pub fn format(&self) -> PcmFormat {
        self.pcm_format
    }

    pub fn duration_seconds(&self) -> f64 {
        self.duration_seconds
    }

    pub fn total_frames(&self) -> Option<u64> {
        self.total_frames
    }

    pub fn position_frames(&self) -> u64 {
        self.position_frames
    }

    pub fn is_eof(&self) -> bool {
        self.eof
    }

    /// Decodes the next packet of interleaved f32 samples into `out`.
    /// Returns the number of interleaved samples pushed (0 means clean EOF).
    pub fn read_packet(&mut self, out: &mut Vec<f32>) -> Result<usize> {
        if self.eof {
            return Ok(0);
        }

        loop {
            let packet = match self.format_reader.next_packet() {
                Ok(packet) => packet,
                Err(SymphError::IoError(err))
                    if err.kind() == std::io::ErrorKind::UnexpectedEof =>
                {
                    self.eof = true;
                    return Ok(0);
                }
                Err(SymphError::ResetRequired) => {
                    self.decoder.reset();
                    continue;
                }
                Err(e) => return Err(Error::Audio(format!("demux error: {e}"))),
            };

            if packet.track_id() != self.track_id {
                continue;
            }

            let decoded = match self.decoder.decode(&packet) {
                Ok(buf) => buf,
                Err(SymphError::DecodeError(_)) => continue,
                Err(SymphError::IoError(err))
                    if err.kind() == std::io::ErrorKind::UnexpectedEof =>
                {
                    self.eof = true;
                    return Ok(0);
                }
                Err(e) => return Err(Error::Audio(format!("decode error: {e}"))),
            };

            let frames = decoded.frames();
            if frames == 0 {
                continue;
            }

            let channels = decoded.spec().channels.count();
            let start_len = out.len();
            let written = copy_interleaved_f32(decoded, &mut self.sample_buf, out);
            if self.skip_frames > 0 {
                let to_skip = (self.skip_frames as usize).min(frames);
                self.skip_frames -= to_skip as u64;
                if to_skip == frames {
                    out.truncate(start_len);
                    continue;
                }
                let drop_samples = to_skip * channels;
                out.drain(start_len..start_len + drop_samples);
                let kept_frames = frames - to_skip;
                self.position_frames += kept_frames as u64;
                return Ok(kept_frames * channels);
            }
            self.position_frames += frames as u64;
            return Ok(written);
        }
    }

    /// Sample-accurate seek to `seconds` (clamped to `[0, duration]`), returning the new frame position.
    pub fn seek(&mut self, seconds: f64) -> Result<u64> {
        let clamped = if self.duration_seconds > 0.0 {
            seconds.clamp(0.0, self.duration_seconds)
        } else {
            seconds.max(0.0)
        };

        let target = Time::from(clamped);
        // Use Coarse seek first: FLAC, WAV, MP4, and Ogg still locate the exact frame via
        // binary search / sample tables, while MP3 jumps in O(1) instead of linearly scanning
        // from byte 0 on every backward scrub. Fall back to Accurate if Coarse is unseekable.
        let seeked = match self.format_reader.seek(
            SeekMode::Coarse,
            SeekTo::Time {
                time: target,
                track_id: Some(self.track_id),
            },
        ) {
            Ok(s) => s,
            Err(_) => self
                .format_reader
                .seek(
                    SeekMode::Accurate,
                    SeekTo::Time {
                        time: target,
                        track_id: Some(self.track_id),
                    },
                )
                .map_err(|e| Error::Audio(format!("seek failed: {e}")))?,
        };

        self.decoder.reset();
        self.eof = false;
        self.skip_frames = seeked.required_ts.saturating_sub(seeked.actual_ts);
        self.position_frames = seeked.required_ts;
        Ok(self.position_frames)
    }
}

fn copy_interleaved_f32(
    decoded: AudioBufferRef<'_>,
    sample_buf: &mut Option<SampleBuffer<f32>>,
    out: &mut Vec<f32>,
) -> usize {
    let spec = *decoded.spec();
    let capacity = decoded.capacity() as u64;
    let needs_alloc = sample_buf
        .as_ref()
        .is_none_or(|b| b.capacity() < decoded.frames() * spec.channels.count());
    if needs_alloc {
        *sample_buf = Some(SampleBuffer::<f32>::new(capacity, spec));
    }
    let buf = sample_buf.as_mut().expect("sample buffer initialized");
    buf.copy_interleaved_ref(decoded);
    let samples = buf.samples();
    out.extend_from_slice(samples);
    samples.len()
}

#[cfg(test)]
pub(crate) mod test_wav {
    use std::path::Path;

    pub fn write_pcm16_wav(path: &Path, sample_rate: u32, channels: u16, samples: &[i16]) {
        let bits: u16 = 16;
        let data_size = (samples.len() * 2) as u32;
        let byte_rate = sample_rate * channels as u32 * 2;
        let block_align = channels * 2;
        let mut buf = Vec::with_capacity(44 + data_size as usize);
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&(36 + data_size).to_le_bytes());
        buf.extend_from_slice(b"WAVEfmt ");
        buf.extend_from_slice(&16u32.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.extend_from_slice(&channels.to_le_bytes());
        buf.extend_from_slice(&sample_rate.to_le_bytes());
        buf.extend_from_slice(&byte_rate.to_le_bytes());
        buf.extend_from_slice(&block_align.to_le_bytes());
        buf.extend_from_slice(&bits.to_le_bytes());
        buf.extend_from_slice(b"data");
        buf.extend_from_slice(&data_size.to_le_bytes());
        for &s in samples {
            buf.extend_from_slice(&s.to_le_bytes());
        }
        std::fs::write(path, buf).unwrap();
    }

    pub fn write_pcm24_wav(path: &Path, sample_rate: u32, channels: u16, samples: &[i32]) {
        let bits: u16 = 24;
        let data_size = (samples.len() * 3) as u32;
        let byte_rate = sample_rate * channels as u32 * 3;
        let block_align = channels * 3;
        let mut buf = Vec::with_capacity(44 + data_size as usize);
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&(36 + data_size).to_le_bytes());
        buf.extend_from_slice(b"WAVEfmt ");
        buf.extend_from_slice(&16u32.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.extend_from_slice(&channels.to_le_bytes());
        buf.extend_from_slice(&sample_rate.to_le_bytes());
        buf.extend_from_slice(&byte_rate.to_le_bytes());
        buf.extend_from_slice(&block_align.to_le_bytes());
        buf.extend_from_slice(&bits.to_le_bytes());
        buf.extend_from_slice(b"data");
        buf.extend_from_slice(&data_size.to_le_bytes());
        for &s in samples {
            let bytes = s.to_le_bytes();
            buf.extend_from_slice(&bytes[0..3]);
        }
        std::fs::write(path, buf).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::test_wav::{write_pcm16_wav, write_pcm24_wav};
    use super::*;

    #[test]
    fn decodes_16bit_wav_bit_exact() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("ramp16.wav");
        let input: Vec<i16> = vec![
            0, 1, -1, 16384, -16384, 32767, -32768, 12345, -23456, 42,
        ];
        write_pcm16_wav(&path, 44_100, 2, &input);

        let mut dec = SymphoniaDecoder::open(&path).unwrap();
        assert_eq!(dec.format(), PcmFormat::new(44_100, 2, 16));
        assert_eq!(dec.total_frames(), Some(5));

        let mut decoded = Vec::new();
        while dec.read_packet(&mut decoded).unwrap() > 0 {}
        assert_eq!(decoded.len(), input.len());

        // Round-trip f32 -> i16 must match every single original 16-bit integer bit-exact
        for (idx, (&orig, &f)) in input.iter().zip(decoded.iter()).enumerate() {
            let back = (f * 32768.0).round().clamp(-32768.0, 32767.0) as i16;
            assert_eq!(back, orig, "mismatch at sample {idx}");
        }
    }

    #[test]
    fn decodes_24bit_wav_bit_exact() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("ramp24.wav");
        let input: Vec<i32> = vec![
            0, 1, -1, 123_456, -654_321, 8_388_607, -8_388_608, 4_194_304,
        ];
        write_pcm24_wav(&path, 96_000, 2, &input);

        let mut dec = SymphoniaDecoder::open(&path).unwrap();
        assert_eq!(dec.format(), PcmFormat::new(96_000, 2, 24));

        let mut decoded = Vec::new();
        while dec.read_packet(&mut decoded).unwrap() > 0 {}
        assert_eq!(decoded.len(), input.len());

        for (idx, (&orig, &f)) in input.iter().zip(decoded.iter()).enumerate() {
            let back = (f as f64 * 8_388_608.0).round().clamp(-8_388_608.0, 8_388_607.0) as i32;
            assert_eq!(back, orig, "mismatch at 24-bit sample {idx}");
        }
    }

    #[test]
    fn seek_forward_backward_and_to_zero() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("seek.wav");
        // 2 seconds stereo at 1000 Hz: first second = 1000, second second = -1000
        let mut samples = Vec::with_capacity(4000);
        for _ in 0..1000 {
            samples.push(1000i16);
            samples.push(1000i16);
        }
        for _ in 0..1000 {
            samples.push(-1000i16);
            samples.push(-1000i16);
        }
        write_pcm16_wav(&path, 1000, 2, &samples);

        let mut dec = SymphoniaDecoder::open(&path).unwrap();
        assert!((dec.duration_seconds() - 2.0).abs() < 0.01);

        // Seek into second half -> samples should be negative
        dec.seek(1.25).unwrap();
        let mut out = Vec::new();
        dec.read_packet(&mut out).unwrap();
        assert!(!out.is_empty());
        assert!(out[0] < 0.0);

        // Seek back to 0 -> samples should be positive
        dec.seek(0.0).unwrap();
        out.clear();
        dec.read_packet(&mut out).unwrap();
        assert!(!out.is_empty());
        assert!(out[0] > 0.0);
    }

    #[test]
    fn unhappy_missing_empty_and_corrupt_files_error_cleanly() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(matches!(
            SymphoniaDecoder::open(&tmp.path().join("nope.flac")),
            Err(Error::NotFound(_))
        ));

        let empty = tmp.path().join("empty.wav");
        std::fs::write(&empty, b"").unwrap();
        assert!(matches!(SymphoniaDecoder::open(&empty), Err(Error::Audio(_))));

        let garbage = tmp.path().join("broken.flac");
        std::fs::write(&garbage, b"not audio at all").unwrap();
        assert!(matches!(SymphoniaDecoder::open(&garbage), Err(Error::Audio(_))));
    }

    #[test]
    fn memory_buffered_track_seeks_and_decodes_with_zero_disk_access_and_fallback_works() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("buffered.wav");
        // 4 seconds at 1000 Hz stereo: sec 0..2 = +0.25, sec 2..4 = -0.25
        let mut samples = Vec::with_capacity(8000);
        samples.extend(std::iter::repeat_n(8192i16, 4000));
        samples.extend(std::iter::repeat_n(-8192i16, 4000));
        write_pcm16_wav(&path, 1000, 2, &samples);

        // Default open buffers the whole file in RAM
        let mut mem_dec = SymphoniaDecoder::open(&path).unwrap();
        assert!(mem_dec.is_memory_buffered());

        // Fallback streaming open when file exceeds limit
        let mut disk_dec = SymphoniaDecoder::open_with_memory_limit(&path, 0).unwrap();
        assert!(!disk_dec.is_memory_buffered());
        disk_dec.seek(2.25).unwrap();
        let mut disk_out = Vec::new();
        disk_dec.read_packet(&mut disk_out).unwrap();
        assert!(disk_out[0] < 0.0);
        drop(disk_dec);

        // Delete the file on disk — RAM-buffered decoder must still seek and decode cleanly!
        std::fs::remove_file(&path).unwrap();
        mem_dec.seek(2.25).unwrap();
        let mut mem_out = Vec::new();
        mem_dec.read_packet(&mut mem_out).unwrap();
        assert!(!mem_out.is_empty());
        assert!(mem_out.iter().all(|&s| (s + 0.25).abs() < 1e-3));

        mem_dec.seek(0.25).unwrap();
        mem_out.clear();
        mem_dec.read_packet(&mut mem_out).unwrap();
        assert!(!mem_out.is_empty());
        assert!(mem_out.iter().all(|&s| (s - 0.25).abs() < 1e-3));
    }
}
