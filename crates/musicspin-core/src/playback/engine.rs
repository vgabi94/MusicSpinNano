use std::collections::{HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rand::seq::SliceRandom;
use serde::{Deserialize, Serialize};

use crate::audio::decoder::SymphoniaDecoder;
use crate::audio::dsp::{apply_volume_in_place, StreamResampler};
use crate::audio::equalizer::{EqualizerProcessor, EqualizerSettings};
use crate::audio::normalization::{
    compute_gain, is_album_context, NormalizationSettings, TrackReplayGain,
};
use crate::audio::output::{AudioOutputProvider, AudioOutputStream, DefaultDeviceProbe};
use crate::audio::{AudioDeviceInfo, OutputNotice, PcmFormat};
use crate::db::TrackRecord;
use crate::playback::radio_picker::RadioPicker;
use crate::playback::seek::parse_seek;
use crate::playback::{PlaybackState, RepeatMode};
use crate::radio::RadioFilter;
use crate::{Error, Result};

const RING_SECONDS: usize = 2;
const PREV_RESTART_THRESHOLD_SECS: f64 = 3.0;
const DECLICK_MS: u32 = 5;
const CONSUMER_IDLE: usize = 2;
const FADE_NONE: u8 = 0;
const FADE_OUT_REQUESTED: u8 = 1;
const FADE_OUT_DONE: u8 = 2;
const DEVICE_RECOVERY_RETRY_INTERVAL: Duration = Duration::from_millis(350);
/// Standard 74-minute Red Book audio CD capacity used as the continuous virtual disc span in radio mode.
pub const RADIO_VIRTUAL_DISC_SECS: f64 = 74.0 * 60.0;

/// Computes continuous 0.0..=1.0 disc progress across the active playback queue in play order
/// so the CD CLV speed curve glides seamlessly from inner hub to outer rim without resetting
/// between tracks.
pub fn compute_disc_progress(
    queue: &[TrackRecord],
    play_order: &[usize],
    active_index: usize,
    position_seconds: f64,
    current_duration_seconds: f64,
    is_radio: bool,
) -> f64 {
    if queue.is_empty() || active_index >= queue.len() {
        return 0.0;
    }

    let order_pos = play_order.iter().position(|&idx| idx == active_index);
    let prior_secs: f64 = if let Some(op) = order_pos {
        play_order[..op]
            .iter()
            .filter_map(|&idx| queue.get(idx))
            .map(|t| t.duration_seconds.max(0.0))
            .sum()
    } else {
        queue
            .iter()
            .take(active_index)
            .map(|t| t.duration_seconds.max(0.0))
            .sum()
    };

    let active_dur = if current_duration_seconds.is_finite() && current_duration_seconds > 0.0 {
        current_duration_seconds
    } else {
        queue[active_index].duration_seconds.max(0.0)
    };
    let pos = if position_seconds.is_finite() {
        if active_dur > 0.0 {
            position_seconds.clamp(0.0, active_dur)
        } else {
            position_seconds.max(0.0)
        }
    } else {
        0.0
    };
    let elapsed = prior_secs + pos;

    if is_radio {
        return (elapsed / RADIO_VIRTUAL_DISC_SECS).clamp(0.0, 1.0);
    }

    let remaining_secs: f64 = if let Some(op) = order_pos {
        play_order[op + 1..]
            .iter()
            .filter_map(|&idx| queue.get(idx))
            .map(|t| t.duration_seconds.max(0.0))
            .sum()
    } else {
        queue
            .iter()
            .skip(active_index + 1)
            .map(|t| t.duration_seconds.max(0.0))
            .sum()
    };
    let total_secs = prior_secs + active_dur + remaining_secs;
    if total_secs <= 0.0 {
        0.0
    } else {
        (elapsed / total_secs).clamp(0.0, 1.0)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkippedTrack {
    pub path: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaybackStatus {
    pub state: PlaybackState,
    pub current_index: Option<usize>,
    pub current_track: Option<TrackRecord>,
    pub position_seconds: f64,
    pub duration_seconds: f64,
    pub volume: f32,
    pub repeat: RepeatMode,
    pub shuffle: bool,
    pub exclusive_requested: bool,
    pub exclusive_active: bool,
    pub gapless: bool,
    pub stream_format: Option<PcmFormat>,
    pub output_device_name: Option<String>,
    pub queue_count: usize,
    pub queue_duration_seconds: f64,
    pub notice: Option<OutputNotice>,
    pub underruns: u64,
    pub skipped: Vec<SkippedTrack>,
    pub is_radio: bool,
    pub radio_description: Option<String>,
    pub radio_pool_count: usize,
}

impl PlaybackStatus {
    /// True when the user enabled Exclusive mode, but the active output fell back to shared mode.
    pub fn is_exclusive_refused(&self) -> bool {
        self.exclusive_requested
            && ((self.stream_format.is_some() && !self.exclusive_active)
                || matches!(
                    self.notice,
                    Some(OutputNotice::ExclusiveFellBackToShared { .. })
                ))
    }
}

struct ActiveRadio {
    filter: RadioFilter,
    picker: RadioPicker,
}

struct QueueNavigator {
    queue: Vec<TrackRecord>,
    play_order: Vec<usize>,
    decode_order_pos: usize,
    repeat: RepeatMode,
    shuffle: bool,
    radio: Option<ActiveRadio>,
}

impl QueueNavigator {
    fn new() -> Self {
        Self {
            queue: Vec::new(),
            play_order: Vec::new(),
            decode_order_pos: 0,
            repeat: RepeatMode::Off,
            shuffle: false,
            radio: None,
        }
    }

    fn is_radio(&self) -> bool {
        self.radio.is_some()
    }

    fn rebuild_order(&mut self, keep_track_index: Option<usize>) {
        let len = self.queue.len();
        let mut order: Vec<usize> = (0..len).collect();
        if self.shuffle && !self.is_radio() && len > 1 {
            let mut rng = rand::rng();
            order.shuffle(&mut rng);
            if let Some(keep) = keep_track_index {
                if let Some(pos) = order.iter().position(|&idx| idx == keep) {
                    order.swap(0, pos);
                }
            }
        }
        self.decode_order_pos = keep_track_index
            .and_then(|k| order.iter().position(|&idx| idx == k))
            .unwrap_or(0);
        self.play_order = order;
    }

    fn next_for_decoder(&mut self) -> Option<(usize, TrackRecord)> {
        if self.queue.is_empty() {
            return None;
        }
        if let Some(radio) = &mut self.radio {
            if self.repeat == RepeatMode::One {
                let idx = self.play_order.get(self.decode_order_pos).copied()?;
                return Some((idx, self.queue[idx].clone()));
            }
            let next_track = radio.picker.next_track();
            self.queue.push(next_track.clone());
            let new_idx = self.queue.len() - 1;
            self.play_order.push(new_idx);
            self.decode_order_pos = self.play_order.len() - 1;
            return Some((new_idx, next_track));
        }

        if self.repeat == RepeatMode::One {
            let idx = self.play_order.get(self.decode_order_pos).copied()?;
            return Some((idx, self.queue[idx].clone()));
        }

        if self.decode_order_pos + 1 < self.play_order.len() {
            self.decode_order_pos += 1;
            let idx = self.play_order[self.decode_order_pos];
            return Some((idx, self.queue[idx].clone()));
        }

        if self.repeat == RepeatMode::All && !self.play_order.is_empty() {
            self.decode_order_pos = 0;
            let idx = self.play_order[0];
            return Some((idx, self.queue[idx].clone()));
        }

        None
    }

    fn visible_queue(&self, active_index: Option<usize>) -> Vec<(TrackRecord, bool)> {
        if let Some(radio) = &self.radio {
            let mut out = Vec::new();
            if let Some(idx) = active_index.filter(|&i| i < self.queue.len()) {
                out.push((self.queue[idx].clone(), false));
            }
            for pick in radio.picker.lookahead() {
                out.push((pick, true));
            }
            out
        } else {
            self.queue.iter().cloned().map(|t| (t, false)).collect()
        }
    }

    fn replay_gain_for(&self, queue_index: usize) -> TrackReplayGain {
        let Some(item) = self.queue.get(queue_index) else {
            return TrackReplayGain::default();
        };
        let order_pos = self.play_order.iter().position(|&i| i == queue_index);
        let prev = order_pos
            .and_then(|p| p.checked_sub(1))
            .and_then(|p| self.play_order.get(p))
            .and_then(|&i| self.queue.get(i));
        let next = order_pos
            .and_then(|p| self.play_order.get(p + 1))
            .and_then(|&i| self.queue.get(i));
        let album_ctx = is_album_context(item, prev, next, self.shuffle, self.is_radio());
        TrackReplayGain::from_track(item, album_ctx)
    }
}

struct TrackBoundary {
    at_stream_frame: u64,
    queue_index: usize,
    duration_seconds: f64,
    replay_gain: TrackReplayGain,
}

struct TimelineBookkeeping {
    boundaries: VecDeque<TrackBoundary>,
    pending_reopen: Option<usize>,
}

impl TimelineBookkeeping {
    fn clear(&mut self) {
        self.boundaries.clear();
        self.pending_reopen = None;
    }
}

/// Commands delivered from the control thread to the live decode thread so seeking and
/// same-format track switches happen in-place without closing or reopening the audio device.
enum DecodeCmd {
    Seek {
        seconds: f64,
        reply: mpsc::SyncSender<Result<f64>>,
    },
    Retarget {
        queue_index: usize,
        decoder: Box<SymphoniaDecoder>,
        seek_offset_secs: f64,
        reply: mpsc::SyncSender<()>,
    },
    Stop,
}

/// Lock-free single-producer single-consumer (SPSC) PCM ring buffer.
/// Stores `f32` samples as `AtomicU32` bit patterns so the real-time audio callback
/// never acquires a mutex, never spins on a lock, and never suffers priority inversion.
struct PcmRing {
    buf: Box<[AtomicU32]>,
    read: AtomicUsize,
    write: AtomicUsize,
}

impl PcmRing {
    fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        let buf = (0..cap)
            .map(|_| AtomicU32::new(0))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self {
            buf,
            read: AtomicUsize::new(0),
            write: AtomicUsize::new(0),
        }
    }

    fn clear(&self) {
        self.read.store(0, Ordering::Release);
        self.write.store(0, Ordering::Release);
    }

    #[cfg(test)]
    fn vacant(&self) -> usize {
        let w = self.write.load(Ordering::Acquire);
        let r = self.read.load(Ordering::Acquire);
        self.buf.len().saturating_sub(w.wrapping_sub(r))
    }

    fn push_slice(&self, src: &[f32]) -> usize {
        let cap = self.buf.len();
        let w = self.write.load(Ordering::Relaxed);
        let r = self.read.load(Ordering::Acquire);
        let used = w.wrapping_sub(r);
        let count = src.len().min(cap.saturating_sub(used));
        if count == 0 {
            return 0;
        }
        let mut idx = w % cap;
        for &sample in &src[..count] {
            self.buf[idx].store(sample.to_bits(), Ordering::Relaxed);
            idx += 1;
            if idx == cap {
                idx = 0;
            }
        }
        self.write.store(w.wrapping_add(count), Ordering::Release);
        count
    }

    fn pop_slice(&self, dst: &mut [f32]) -> usize {
        let cap = self.buf.len();
        let r = self.read.load(Ordering::Relaxed);
        let w = self.write.load(Ordering::Acquire);
        let avail = w.wrapping_sub(r);
        let count = dst.len().min(avail);
        if count == 0 {
            return 0;
        }
        let mut idx = r % cap;
        for slot in &mut dst[..count] {
            *slot = f32::from_bits(self.buf[idx].load(Ordering::Relaxed));
            idx += 1;
            if idx == cap {
                idx = 0;
            }
        }
        self.read.store(r.wrapping_add(count), Ordering::Release);
        count
    }
}

fn declick_frames_for_rate(sample_rate: u32) -> usize {
    ((sample_rate as usize * DECLICK_MS as usize) / 1000).max(1)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeclickMode {
    Idle,
    Splice,
    FadeIn,
    FadeOut,
    Silenced,
}

/// Real-time ~5 ms raised-cosine de-click processor for the audio callback.
/// Completely bypasses audio (zero samples modified) in `Idle` mode so normal playback
/// and gapless transitions stay 100% bit-exact.
struct DeclickProcessor {
    mode: DeclickMode,
    pos: usize,
    total_frames: usize,
    channels: usize,
    last_sample: Vec<f32>,
    splice_from: Vec<f32>,
}

impl DeclickProcessor {
    fn new(sample_rate: u32, channels: usize) -> Self {
        let ch = channels.max(1);
        Self {
            mode: DeclickMode::Idle,
            pos: 0,
            total_frames: declick_frames_for_rate(sample_rate),
            channels: ch,
            last_sample: vec![0.0; ch],
            splice_from: vec![0.0; ch],
        }
    }

    fn configure(&mut self, sample_rate: u32, channels: usize) {
        let ch = channels.max(1);
        let total = declick_frames_for_rate(sample_rate);
        if self.channels != ch {
            self.channels = ch;
            self.last_sample.resize(ch, 0.0);
            self.splice_from.resize(ch, 0.0);
        }
        self.total_frames = total;
    }

    fn raised_cosine(step: usize, total: usize) -> f32 {
        let t = (step as f32 / total.max(1) as f32).clamp(0.0, 1.0);
        0.5 * (1.0 - (std::f32::consts::PI * t).cos())
    }

    fn trigger_splice(&mut self) {
        if self.last_sample.iter().any(|&s| s.abs() > 1e-6) {
            self.splice_from.copy_from_slice(&self.last_sample);
            self.mode = DeclickMode::Splice;
            self.pos = 0;
        }
    }

    fn trigger_fade_in(&mut self) {
        self.mode = DeclickMode::FadeIn;
        self.pos = 0;
    }

    fn trigger_fade_out(&mut self) {
        match self.mode {
            DeclickMode::FadeOut | DeclickMode::Silenced => {}
            _ => {
                if self.last_sample.iter().all(|&s| s.abs() <= 1e-6) {
                    self.mode = DeclickMode::Silenced;
                } else {
                    self.mode = DeclickMode::FadeOut;
                    self.pos = 0;
                }
            }
        }
    }

    fn reset_from_fade_out(&mut self) {
        if matches!(self.mode, DeclickMode::FadeOut | DeclickMode::Silenced) {
            self.mode = DeclickMode::Idle;
            self.pos = 0;
        }
    }

    fn mark_silenced(&mut self) {
        self.mode = DeclickMode::Silenced;
        self.last_sample.fill(0.0);
    }

    /// Processes interleaved samples in-place. Returns `true` when fade-out has reached `Silenced`.
    fn process(&mut self, buf: &mut [f32]) -> bool {
        let ch = self.channels;
        if buf.is_empty() || ch == 0 {
            return self.mode == DeclickMode::Silenced;
        }
        let frames = buf.len() / ch;
        if frames == 0 {
            return self.mode == DeclickMode::Silenced;
        }

        if self.mode == DeclickMode::Idle {
            let last_base = (frames - 1) * ch;
            self.last_sample.copy_from_slice(&buf[last_base..last_base + ch]);
            return false;
        }

        if self.mode == DeclickMode::Silenced {
            buf.fill(0.0);
            self.last_sample.fill(0.0);
            return true;
        }

        for f in 0..frames {
            let base = f * ch;
            match self.mode {
                DeclickMode::Idle => break,
                DeclickMode::Splice => {
                    self.pos += 1;
                    let w = Self::raised_cosine(self.pos, self.total_frames);
                    let inv = 1.0 - w;
                    for c in 0..ch {
                        buf[base + c] = self.splice_from[c] * inv + buf[base + c] * w;
                    }
                    if self.pos >= self.total_frames {
                        self.mode = DeclickMode::Idle;
                    }
                }
                DeclickMode::FadeIn => {
                    self.pos += 1;
                    let w = Self::raised_cosine(self.pos, self.total_frames);
                    for c in 0..ch {
                        buf[base + c] *= w;
                    }
                    if self.pos >= self.total_frames {
                        self.mode = DeclickMode::Idle;
                    }
                }
                DeclickMode::FadeOut => {
                    self.pos += 1;
                    let w = 1.0 - Self::raised_cosine(self.pos, self.total_frames);
                    for c in 0..ch {
                        buf[base + c] *= w;
                    }
                    if self.pos >= self.total_frames {
                        self.mode = DeclickMode::Silenced;
                    }
                }
                DeclickMode::Silenced => {
                    buf[base..].fill(0.0);
                    break;
                }
            }
        }

        let last_base = (frames - 1) * ch;
        self.last_sample.copy_from_slice(&buf[last_base..last_base + ch]);
        self.mode == DeclickMode::Silenced
    }
}

struct RingBank {
    ring: PcmRing,
    frames_played: AtomicU64,
    track_start_frame: AtomicU64,
    track_seek_offset_secs_bits: AtomicU64,
    active_queue_index: AtomicUsize,
    active_duration_bits: AtomicU64,
    next_boundary_frame: AtomicU64,
    eos_frame: AtomicU64,
    eos_reached: AtomicBool,
    buffered_ready: AtomicBool,
    active_rg: Mutex<TrackReplayGain>,
    rg_version: AtomicU64,
    timeline: Mutex<TimelineBookkeeping>,
}

impl RingBank {
    fn new(
        ring_cap: usize,
        queue_index: usize,
        seek_offset_secs: f64,
        duration_secs: f64,
        rg: TrackReplayGain,
    ) -> Self {
        Self {
            ring: PcmRing::new(ring_cap),
            frames_played: AtomicU64::new(0),
            track_start_frame: AtomicU64::new(0),
            track_seek_offset_secs_bits: AtomicU64::new(seek_offset_secs.to_bits()),
            active_queue_index: AtomicUsize::new(queue_index),
            active_duration_bits: AtomicU64::new(duration_secs.to_bits()),
            next_boundary_frame: AtomicU64::new(u64::MAX),
            eos_frame: AtomicU64::new(u64::MAX),
            eos_reached: AtomicBool::new(false),
            buffered_ready: AtomicBool::new(false),
            active_rg: Mutex::new(rg),
            rg_version: AtomicU64::new(1),
            timeline: Mutex::new(TimelineBookkeeping {
                boundaries: VecDeque::new(),
                pending_reopen: None,
            }),
        }
    }

    fn reset(
        &self,
        queue_index: usize,
        seek_offset_secs: f64,
        duration_secs: f64,
        rg: TrackReplayGain,
    ) {
        self.ring.clear();
        self.frames_played.store(0, Ordering::Release);
        self.track_start_frame.store(0, Ordering::Release);
        self.track_seek_offset_secs_bits
            .store(seek_offset_secs.to_bits(), Ordering::Release);
        self.active_queue_index.store(queue_index, Ordering::Release);
        self.active_duration_bits
            .store(duration_secs.to_bits(), Ordering::Release);
        self.next_boundary_frame.store(u64::MAX, Ordering::Release);
        self.eos_frame.store(u64::MAX, Ordering::Release);
        self.eos_reached.store(false, Ordering::Release);
        self.buffered_ready.store(false, Ordering::Release);
        *self.active_rg.lock().unwrap() = rg;
        self.rg_version.fetch_add(1, Ordering::AcqRel);
        self.timeline.lock().unwrap().clear();
    }
}

struct SessionShared {
    banks: [RingBank; 2],
    active_bank: AtomicUsize,
    consumer_bank: AtomicUsize,
    generation: AtomicU64,
    volume_bits: Arc<AtomicU32>,
    eq_settings: Arc<Mutex<EqualizerSettings>>,
    eq_version: Arc<AtomicU64>,
    norm_settings: Arc<Mutex<NormalizationSettings>>,
    norm_version: Arc<AtomicU64>,
    underruns: AtomicU64,
    /// Number of in-flight control commands (`Seek`/`Retarget`) waiting for the decode thread,
    /// used to immediately interrupt a full-ring push sleep even when playback is paused.
    cmd_pending: AtomicU64,
    /// Coordinates ~5 ms de-click fade-out on pause/stop and fade-in on resume.
    fade_out_state: AtomicU8,
    fade_in_requested: AtomicBool,
    skipped: Mutex<Vec<SkippedTrack>>,
}

impl SessionShared {
    fn active_bank_ref(&self) -> &RingBank {
        &self.banks[self.active_bank.load(Ordering::Acquire)]
    }
}

struct ActiveSession {
    stream: Box<dyn AudioOutputStream>,
    stop_decoder: Arc<AtomicBool>,
    cmd_tx: mpsc::Sender<DecodeCmd>,
    decoder_thread: Option<JoinHandle<()>>,
    shared: Arc<SessionShared>,
}

impl ActiveSession {
    fn close(&mut self) {
        self.stream.close();
        self.stop_decoder.store(true, Ordering::Release);
        let _ = self.cmd_tx.send(DecodeCmd::Stop);
        if let Some(handle) = self.decoder_thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for ActiveSession {
    fn drop(&mut self) {
        self.close();
    }
}

struct PendingDeviceRecovery {
    queue_index: usize,
    position_seconds: f64,
    resume_playing: bool,
    last_attempt: Instant,
}

pub struct PlaybackEngine {
    provider: Arc<dyn AudioOutputProvider>,
    nav: Arc<Mutex<QueueNavigator>>,
    session: Option<ActiveSession>,
    state: PlaybackState,
    current_index: Option<usize>,
    volume_bits: Arc<AtomicU32>,
    eq_settings: Arc<Mutex<EqualizerSettings>>,
    eq_version: Arc<AtomicU64>,
    norm_settings: Arc<Mutex<NormalizationSettings>>,
    norm_version: Arc<AtomicU64>,
    exclusive: bool,
    gapless: bool,
    device_name: Option<String>,
    observed_default_device: Option<Option<AudioDeviceInfo>>,
    pending_device_recovery: Option<PendingDeviceRecovery>,
    last_notice: Option<OutputNotice>,
    skipped: Vec<SkippedTrack>,
}

impl PlaybackEngine {
    pub fn new(provider: Arc<dyn AudioOutputProvider>) -> Self {
        Self {
            provider,
            nav: Arc::new(Mutex::new(QueueNavigator::new())),
            session: None,
            state: PlaybackState::Stopped,
            current_index: None,
            volume_bits: Arc::new(AtomicU32::new(1.0_f32.to_bits())),
            eq_settings: Arc::new(Mutex::new(EqualizerSettings::default())),
            eq_version: Arc::new(AtomicU64::new(0)),
            norm_settings: Arc::new(Mutex::new(NormalizationSettings::default())),
            norm_version: Arc::new(AtomicU64::new(0)),
            exclusive: false,
            gapless: true,
            device_name: None,
            observed_default_device: None,
            pending_device_recovery: None,
            last_notice: None,
            skipped: Vec::new(),
        }
    }

    pub fn set_equalizer(&mut self, settings: EqualizerSettings) {
        *self.eq_settings.lock().unwrap() = settings.clamped();
        self.eq_version.fetch_add(1, Ordering::AcqRel);
    }

    pub fn equalizer(&self) -> EqualizerSettings {
        self.eq_settings.lock().unwrap().clone()
    }

    pub fn set_normalization(&mut self, settings: NormalizationSettings) {
        *self.norm_settings.lock().unwrap() = settings.clamped();
        self.norm_version.fetch_add(1, Ordering::AcqRel);
    }

    pub fn normalization(&self) -> NormalizationSettings {
        *self.norm_settings.lock().unwrap()
    }

    pub fn set_gapless(&mut self, gapless: bool) {
        self.gapless = gapless;
    }

    pub fn set_device_name(&mut self, device: Option<String>) -> Result<()> {
        self.device_name = device;
        self.pending_device_recovery = None;
        self.sync_observed_default_device();
        self.reopen_current_if_active()
    }

    pub fn observed_default_device(&self) -> DefaultDeviceProbe {
        match &self.observed_default_device {
            None => DefaultDeviceProbe::Unavailable,
            Some(None) => DefaultDeviceProbe::NoDevice,
            Some(Some(dev)) => DefaultDeviceProbe::Device(dev.clone()),
        }
    }

    fn uses_system_default(&self) -> bool {
        self.device_name
            .as_deref()
            .is_none_or(|s| s.trim().is_empty())
    }

    fn sync_observed_default_device(&mut self) {
        match self.provider.default_device_probe() {
            DefaultDeviceProbe::Unavailable => {}
            DefaultDeviceProbe::NoDevice => {
                self.observed_default_device = Some(None);
            }
            DefaultDeviceProbe::Device(dev) => {
                self.observed_default_device = Some(Some(dev));
            }
        }
    }

    pub fn set_exclusive(&mut self, exclusive: bool) -> Result<()> {
        if self.exclusive == exclusive {
            return Ok(());
        }
        self.exclusive = exclusive;
        if !exclusive {
            self.last_notice = None;
        }
        self.reopen_current_if_active()
    }

    pub fn set_volume(&mut self, volume: f32) {
        let clamped = volume.clamp(0.0, 1.0);
        self.volume_bits.store(clamped.to_bits(), Ordering::Release);
    }

    pub fn volume(&self) -> f32 {
        f32::from_bits(self.volume_bits.load(Ordering::Acquire))
    }

    pub fn set_repeat(&mut self, mode: RepeatMode) {
        self.nav.lock().unwrap().repeat = mode;
    }

    pub fn set_shuffle(&mut self, shuffle: bool) {
        let mut nav = self.nav.lock().unwrap();
        if nav.is_radio() {
            return;
        }
        nav.shuffle = shuffle;
        let active = self.active_queue_index();
        nav.rebuild_order(active);
    }

    pub fn load_queue(
        &mut self,
        tracks: Vec<TrackRecord>,
        start_index: usize,
        auto_play: bool,
    ) -> Result<()> {
        self.stop();
        self.skipped.clear();
        if tracks.is_empty() {
            let mut nav = self.nav.lock().unwrap();
            nav.queue.clear();
            nav.play_order.clear();
            nav.radio = None;
            return Ok(());
        }

        let start = start_index.min(tracks.len() - 1);
        {
            let mut nav = self.nav.lock().unwrap();
            nav.radio = None;
            nav.queue = tracks;
            nav.rebuild_order(Some(start));
        }

        self.start_or_retarget_index(start, 0.0, auto_play, true)
    }

    /// Appends tracks to the end of the current queue without interrupting playback.
    /// If the queue is empty, loads the tracks paused and ready to play.
    pub fn append_tracks(&mut self, tracks: Vec<TrackRecord>) -> Result<()> {
        if tracks.is_empty() {
            return Ok(());
        }
        let was_empty = self.nav.lock().unwrap().queue.is_empty();
        if was_empty {
            return self.load_queue(tracks, 0, false);
        }
        let mut nav = self.nav.lock().unwrap();
        nav.radio = None;
        let base = nav.queue.len();
        let added = tracks.len();
        nav.queue.extend(tracks);
        for idx in base..base + added {
            nav.play_order.push(idx);
        }
        Ok(())
    }

    /// Inserts tracks immediately after the currently active track ("Play Next") without
    /// interrupting playback. If the queue is empty, loads the tracks paused and ready to play.
    pub fn insert_tracks_next(&mut self, tracks: Vec<TrackRecord>) -> Result<()> {
        if tracks.is_empty() {
            return Ok(());
        }
        let was_empty = self.nav.lock().unwrap().queue.is_empty();
        if was_empty {
            return self.load_queue(tracks, 0, false);
        }
        let active = self.active_queue_index();
        let mut nav = self.nav.lock().unwrap();
        nav.radio = None;
        let added = tracks.len();
        let insert_at = active
            .map(|a| (a + 1).min(nav.queue.len()))
            .unwrap_or(0);

        for slot in &mut nav.play_order {
            if *slot >= insert_at {
                *slot += added;
            }
        }
        nav.queue.splice(insert_at..insert_at, tracks);

        let order_insert_pos = active
            .and_then(|a| nav.play_order.iter().position(|&idx| idx == a))
            .map(|p| (p + 1).min(nav.play_order.len()))
            .unwrap_or(0);
        let new_indices: Vec<usize> = (insert_at..insert_at + added).collect();
        nav.play_order
            .splice(order_insert_pos..order_insert_pos, new_indices);
        if let Some(a) = active {
            if let Some(pos) = nav.play_order.iter().position(|&idx| idx == a) {
                nav.decode_order_pos = pos;
            }
        }
        drop(nav);

        if let Some(cur) = &mut self.current_index {
            if *cur >= insert_at {
                *cur += added;
            }
        }
        if let Some(session) = &self.session {
            let bank = session.shared.active_bank_ref();
            let cur = bank.active_queue_index.load(Ordering::Acquire);
            if cur >= insert_at {
                bank.active_queue_index
                    .store(cur + added, Ordering::Release);
            }
            let mut tl = bank.timeline.lock().unwrap();
            for b in &mut tl.boundaries {
                if b.queue_index >= insert_at {
                    b.queue_index += added;
                }
            }
        }
        Ok(())
    }

    /// Removes a non-active entry from the queue by 0-based index without interrupting playback.
    pub fn remove_queue_index(&mut self, index: usize) -> Result<TrackRecord> {
        let active = self.active_queue_index();
        let mut nav = self.nav.lock().unwrap();
        if index >= nav.queue.len() {
            return Err(Error::InvalidArgument(format!(
                "queue index {index} out of range (len {})",
                nav.queue.len()
            )));
        }
        if active == Some(index) {
            return Err(Error::InvalidArgument(
                "cannot remove the currently playing track; skip to another track first".into(),
            ));
        }

        let removed = nav.queue.remove(index);
        nav.play_order.retain(|&i| i != index);
        for slot in &mut nav.play_order {
            if *slot > index {
                *slot -= 1;
            }
        }
        let remapped_active = active.map(|a| if a > index { a - 1 } else { a });
        if let Some(a) = remapped_active {
            if let Some(pos) = nav.play_order.iter().position(|&i| i == a) {
                nav.decode_order_pos = pos;
            }
        } else if !nav.play_order.is_empty() {
            nav.decode_order_pos = nav.decode_order_pos.min(nav.play_order.len() - 1);
        } else {
            nav.decode_order_pos = 0;
        }
        drop(nav);

        if let Some(cur) = &mut self.current_index {
            if *cur > index {
                *cur -= 1;
            }
        }
        if let Some(session) = &self.session {
            let bank = session.shared.active_bank_ref();
            let cur = bank.active_queue_index.load(Ordering::Acquire);
            if cur > index {
                bank.active_queue_index.store(cur - 1, Ordering::Release);
            }
            let mut tl = bank.timeline.lock().unwrap();
            tl.boundaries.retain(|b| b.queue_index != index);
            for b in &mut tl.boundaries {
                if b.queue_index > index {
                    b.queue_index -= 1;
                }
            }
        }
        Ok(removed)
    }

    /// Moves a queue entry from 0-based `from` to 0-based `to` without interrupting playback.
    pub fn move_queue_index(&mut self, from: usize, to: usize) -> Result<()> {
        let active = self.active_queue_index();
        let mut nav = self.nav.lock().unwrap();
        let len = nav.queue.len();
        if from >= len || to >= len {
            return Err(Error::InvalidArgument(format!(
                "queue move indices ({from} -> {to}) out of range (len {len})"
            )));
        }
        if from == to {
            return Ok(());
        }

        let item = nav.queue.remove(from);
        nav.queue.insert(to, item);

        let remap = |idx: usize| -> usize {
            if idx == from {
                to
            } else if from < to && idx > from && idx <= to {
                idx - 1
            } else if to < from && idx >= to && idx < from {
                idx + 1
            } else {
                idx
            }
        };

        if nav.shuffle {
            for slot in &mut nav.play_order {
                *slot = remap(*slot);
            }
        } else {
            nav.play_order = (0..len).collect();
        }
        let remapped_active = active.map(remap);
        if let Some(a) = remapped_active {
            if let Some(pos) = nav.play_order.iter().position(|&i| i == a) {
                nav.decode_order_pos = pos;
            }
        }
        drop(nav);

        if let Some(cur) = &mut self.current_index {
            *cur = remap(*cur);
        }
        if let Some(session) = &self.session {
            let bank = session.shared.active_bank_ref();
            let cur = bank.active_queue_index.load(Ordering::Acquire);
            bank.active_queue_index.store(remap(cur), Ordering::Release);
            let mut tl = bank.timeline.lock().unwrap();
            for b in &mut tl.boundaries {
                b.queue_index = remap(b.queue_index);
            }
        }
        Ok(())
    }

    /// Stops playback and clears the entire queue (and any active radio session).
    pub fn clear_queue(&mut self) {
        self.stop();
        self.skipped.clear();
        self.current_index = None;
        let mut nav = self.nav.lock().unwrap();
        nav.queue.clear();
        nav.play_order.clear();
        nav.decode_order_pos = 0;
        nav.radio = None;
    }

    pub fn start_radio(
        &mut self,
        pool: Vec<TrackRecord>,
        filter: RadioFilter,
        favorites: HashSet<String>,
        auto_play: bool,
    ) -> Result<()> {
        let mut picker = RadioPicker::new(pool, favorites, filter.prefer_favorites)?;
        let first = picker.next_track();
        self.stop();
        self.skipped.clear();

        {
            let mut nav = self.nav.lock().unwrap();
            nav.shuffle = false;
            nav.queue = vec![first];
            nav.play_order = vec![0];
            nav.decode_order_pos = 0;
            nav.radio = Some(ActiveRadio { filter, picker });
        }

        self.start_or_retarget_index(0, 0.0, auto_play, true)
    }

    pub fn end_radio(&mut self) {
        let active = self.active_queue_index();
        let mut nav = self.nav.lock().unwrap();
        nav.radio = None;
        if let Some(idx) = active.filter(|&i| i < nav.queue.len()) {
            let kept = nav.queue[idx].clone();
            nav.queue = vec![kept];
            nav.play_order = vec![0];
            nav.decode_order_pos = 0;
            self.current_index = Some(0);
            if let Some(session) = &self.session {
                session
                    .shared
                    .active_bank_ref()
                    .active_queue_index
                    .store(0, Ordering::Release);
            }
        }
    }

    pub fn visible_queue(&self) -> Vec<(TrackRecord, bool)> {
        let active = self.active_queue_index();
        self.nav.lock().unwrap().visible_queue(active)
    }

    pub fn play(&mut self) -> Result<()> {
        if let Some(session) = &mut self.session {
            if session
                .shared
                .active_bank_ref()
                .eos_reached
                .load(Ordering::Acquire)
            {
                if let Some(idx) = self.current_index {
                    return self.start_or_retarget_index(idx, 0.0, true, false);
                }
            }
            session
                .shared
                .fade_out_state
                .store(FADE_NONE, Ordering::Release);
            session.stream.play()?;
            self.state = PlaybackState::Playing;
            return Ok(());
        }

        if let Some(rec) = self.pending_device_recovery.take() {
            match self.start_or_retarget_index(rec.queue_index, rec.position_seconds, true, true) {
                Ok(()) => return Ok(()),
                Err(err) => {
                    self.pending_device_recovery = Some(PendingDeviceRecovery {
                        resume_playing: true,
                        last_attempt: Instant::now(),
                        ..rec
                    });
                    return Err(err);
                }
            }
        }

        let start = self.current_index.unwrap_or(0);
        let has_tracks = !self.nav.lock().unwrap().queue.is_empty();
        if has_tracks {
            self.start_or_retarget_index(start, 0.0, true, true)?;
        }
        Ok(())
    }

    pub fn pause(&mut self) -> Result<()> {
        let was_playing = self.state == PlaybackState::Playing;
        if let Some(session) = &mut self.session {
            fade_out_and_wait(session, was_playing);
            session.stream.pause()?;
            if was_playing {
                session
                    .shared
                    .fade_in_requested
                    .store(true, Ordering::Release);
                self.state = PlaybackState::Paused;
            }
        } else if let Some(rec) = &mut self.pending_device_recovery {
            rec.resume_playing = false;
            self.state = PlaybackState::Paused;
        }
        Ok(())
    }

    pub fn toggle_play(&mut self) -> Result<()> {
        match self.state {
            PlaybackState::Playing => self.pause(),
            PlaybackState::Paused | PlaybackState::Stopped => self.play(),
        }
    }

    pub fn stop(&mut self) {
        let was_playing = self.state == PlaybackState::Playing;
        self.pending_device_recovery = None;
        if let Some(mut session) = self.session.take() {
            fade_out_and_wait(&session, was_playing);
            self.collect_skipped(&session);
            session.close();
        }
        self.state = PlaybackState::Stopped;
    }

    pub fn select_index(&mut self, queue_index: usize, auto_play: bool) -> Result<()> {
        let len = self.nav.lock().unwrap().queue.len();
        if queue_index >= len {
            return Err(Error::InvalidArgument(format!(
                "queue index {queue_index} out of bounds (len {len})"
            )));
        }
        {
            let mut nav = self.nav.lock().unwrap();
            if let Some(pos) = nav.play_order.iter().position(|&i| i == queue_index) {
                nav.decode_order_pos = pos;
            }
        }
        self.start_or_retarget_index(queue_index, 0.0, auto_play, false)
    }

    pub fn next(&mut self) -> Result<()> {
        let playing = self.state == PlaybackState::Playing;
        let next_idx = {
            let mut nav = self.nav.lock().unwrap();
            if nav.queue.is_empty() {
                return Ok(());
            }
            if let Some(active) = self.active_queue_index() {
                if let Some(pos) = nav.play_order.iter().position(|&i| i == active) {
                    nav.decode_order_pos = pos;
                }
            }
            if let Some(radio) = &mut nav.radio {
                let next_track = radio.picker.next_track();
                nav.queue.push(next_track);
                let new_idx = nav.queue.len() - 1;
                nav.play_order.push(new_idx);
                nav.decode_order_pos = nav.play_order.len() - 1;
                Some(new_idx)
            } else if nav.decode_order_pos + 1 < nav.play_order.len() {
                nav.decode_order_pos += 1;
                Some(nav.play_order[nav.decode_order_pos])
            } else if nav.repeat == RepeatMode::All {
                nav.decode_order_pos = 0;
                Some(nav.play_order[0])
            } else {
                None
            }
        };

        if let Some(idx) = next_idx {
            self.start_or_retarget_index(idx, 0.0, playing, false)
        } else {
            self.stop();
            Ok(())
        }
    }

    pub fn prev(&mut self) -> Result<()> {
        let playing = self.state == PlaybackState::Playing;
        let pos = self.current_position_seconds();
        let active = self.active_queue_index();

        if pos > PREV_RESTART_THRESHOLD_SECS {
            return self.seek(0.0);
        }

        let prev_idx = {
            let mut nav = self.nav.lock().unwrap();
            if nav.queue.is_empty() {
                return Ok(());
            }
            if let Some(a) = active {
                if let Some(p) = nav.play_order.iter().position(|&i| i == a) {
                    nav.decode_order_pos = p;
                }
            }
            if nav.decode_order_pos > 0 {
                nav.decode_order_pos -= 1;
                nav.play_order[nav.decode_order_pos]
            } else if nav.repeat == RepeatMode::All {
                nav.decode_order_pos = nav.play_order.len() - 1;
                nav.play_order[nav.decode_order_pos]
            } else {
                nav.play_order[0]
            }
        };

        self.start_or_retarget_index(prev_idx, 0.0, playing, false)
    }

    /// In-place seek: keeps the audio device, decoder, and decode thread open!
    /// Flushes stale ring-buffer samples atomically and seeks the open decoder directly.
    pub fn seek(&mut self, seconds: f64) -> Result<()> {
        let target = seconds.max(0.0);
        if let Some(session) = &self.session {
            // Only seek in-place if the decode thread is still on the currently playing track
            // (not already decoded ahead into a different gapless track).
            let bank = session.shared.active_bank_ref();
            let active_idx = bank.active_queue_index.load(Ordering::Acquire);
            let same_track = {
                let nav = self.nav.lock().unwrap();
                nav.play_order.get(nav.decode_order_pos).copied() == Some(active_idx)
            };

            if same_track && !bank.eos_reached.load(Ordering::Acquire) {
                let (tx, rx) = mpsc::sync_channel(1);
                session.shared.cmd_pending.fetch_add(1, Ordering::AcqRel);
                if session
                    .cmd_tx
                    .send(DecodeCmd::Seek {
                        seconds: target,
                        reply: tx,
                    })
                    .is_ok()
                {
                    if let Ok(res) = rx.recv_timeout(Duration::from_secs(2)) {
                        return res.map(|_| ());
                    }
                } else {
                    session.shared.cmd_pending.fetch_sub(1, Ordering::AcqRel);
                }
            }
        }

        // Fallback if decoder had already advanced to another track or finished EOS:
        // retarget in-place on the SAME open audio device!
        if self.session.is_none() && self.pending_device_recovery.is_some() {
            let dur = self.current_duration_seconds();
            if let Some(rec) = &mut self.pending_device_recovery {
                rec.position_seconds = if dur > 0.0 {
                    target.min(dur)
                } else {
                    target
                };
                return Ok(());
            }
        }
        let Some(idx) = self.active_queue_index() else {
            return Ok(());
        };
        let playing = self.state == PlaybackState::Playing;
        self.start_or_retarget_index(idx, target, playing, false)
    }

    pub fn seek_syntax(&mut self, expr: &str) -> Result<f64> {
        let cur = self.current_position_seconds();
        let dur = self.current_duration_seconds();
        let target = parse_seek(expr, cur, dur)?;
        self.seek(target)?;
        Ok(target)
    }

    pub fn poll(&mut self) -> Result<()> {
        self.check_default_device_changes()?;

        let action = if let Some(session) = &self.session {
            let bank = session.shared.active_bank_ref();
            self.current_index = Some(bank.active_queue_index.load(Ordering::Acquire));
            if bank.eos_reached.load(Ordering::Acquire) {
                let pending = bank.timeline.lock().unwrap().pending_reopen;
                Some(pending)
            } else {
                None
            }
        } else {
            None
        };

        if let Some(pending) = action {
            if let Some(next_idx) = pending {
                let playing = self.state == PlaybackState::Playing;
                self.start_or_retarget_index(next_idx, 0.0, playing, true)?;
            } else {
                self.stop();
            }
        }
        Ok(())
    }

    fn close_session_for_recovery(&mut self, idx: usize, pos: f64, was_playing: bool) {
        self.stop();
        self.current_index = Some(idx);
        self.state = PlaybackState::Paused;
        self.pending_device_recovery = Some(PendingDeviceRecovery {
            queue_index: idx,
            position_seconds: pos,
            resume_playing: was_playing,
            last_attempt: Instant::now(),
        });
    }

    fn check_default_device_changes(&mut self) -> Result<()> {
        let probe = self.provider.default_device_probe();
        let mut default_changed = false;
        let mut has_default_device = true;

        match probe {
            DefaultDeviceProbe::Unavailable => {}
            DefaultDeviceProbe::NoDevice => {
                has_default_device = false;
                match &self.observed_default_device {
                    None => {
                        self.observed_default_device = Some(None);
                    }
                    Some(prev) => {
                        if prev.is_some() {
                            self.observed_default_device = Some(None);
                            default_changed = true;
                        }
                    }
                }
            }
            DefaultDeviceProbe::Device(dev) => match &self.observed_default_device {
                None => {
                    let active_differs = self.uses_system_default()
                        && self
                            .session
                            .as_ref()
                            .and_then(|s| s.stream.device_name())
                            .is_some_and(|open_name| open_name != dev.name);
                    self.observed_default_device = Some(Some(dev));
                    if active_differs {
                        default_changed = true;
                    }
                }
                Some(prev) => {
                    let changed = match prev {
                        Some(old) => old.id != dev.id || old.name != dev.name,
                        None => true,
                    };
                    if changed {
                        self.observed_default_device = Some(Some(dev));
                        default_changed = true;
                    }
                }
            },
        }

        if !self.uses_system_default() {
            self.pending_device_recovery = None;
            return Ok(());
        }

        let stream_invalidated = self
            .session
            .as_ref()
            .is_some_and(|s| s.stream.is_invalidated());

        if self.session.is_some() && (default_changed || stream_invalidated) {
            let Some(idx) = self.active_queue_index() else {
                return Ok(());
            };
            let pos = self.current_position_seconds();
            let was_playing = self.state == PlaybackState::Playing;

            if !has_default_device {
                self.close_session_for_recovery(idx, pos, was_playing);
                return Ok(());
            }

            if self
                .start_or_retarget_index(idx, pos, was_playing, true)
                .is_err()
            {
                self.close_session_for_recovery(idx, pos, was_playing);
            } else {
                self.pending_device_recovery = None;
            }
            return Ok(());
        }

        if let Some(rec) = self.pending_device_recovery.as_ref() {
            let should_retry = has_default_device
                && (default_changed
                    || rec.last_attempt.elapsed() >= DEVICE_RECOVERY_RETRY_INTERVAL);
            if should_retry {
                let idx = rec.queue_index;
                let pos = rec.position_seconds;
                let resume = rec.resume_playing;
                if self.start_or_retarget_index(idx, pos, resume, true).is_ok() {
                    self.pending_device_recovery = None;
                } else if let Some(rec_mut) = self.pending_device_recovery.as_mut() {
                    rec_mut.last_attempt = Instant::now();
                }
            }
        }

        Ok(())
    }

    pub fn status(&mut self) -> PlaybackStatus {
        let _ = self.poll();
        let active_idx = self.active_queue_index();
        let nav = self.nav.lock().unwrap();
        let current_track = active_idx.and_then(|i| nav.queue.get(i).cloned());
        let radio_description = nav.radio.as_ref().map(|r| r.filter.describe());
        let radio_pool_count = nav.radio.as_ref().map(|r| r.picker.pool_len()).unwrap_or(0);
        let is_radio = nav.is_radio();
        let repeat = nav.repeat;
        let shuffle = nav.shuffle && !is_radio;
        let queue_count = if is_radio {
            radio_pool_count
        } else {
            nav.queue.len()
        };
        let queue_duration_seconds: f64 = nav.queue.iter().map(|t| t.duration_seconds).sum();
        drop(nav);

        let (stream_format, output_device_name, exclusive_active, underruns, mut skipped) =
            if let Some(session) = &self.session {
                let s_skipped = session.shared.skipped.lock().unwrap().clone();
                let mut merged = self.skipped.clone();
                merged.extend(s_skipped);
                (
                    Some(session.stream.format()),
                    session
                        .stream
                        .device_name()
                        .map(|s| s.to_string())
                        .or_else(|| self.device_name.clone()),
                    session.stream.is_exclusive(),
                    session.shared.underruns.load(Ordering::Acquire),
                    merged,
                )
            } else {
                (None, self.device_name.clone(), false, 0, self.skipped.clone())
            };
        skipped.dedup_by(|a, b| a.path == b.path && a.reason == b.reason);

        PlaybackStatus {
            state: self.state,
            current_index: active_idx,
            current_track,
            position_seconds: self.current_position_seconds(),
            duration_seconds: self.current_duration_seconds(),
            volume: self.volume(),
            repeat,
            shuffle,
            exclusive_requested: self.exclusive,
            exclusive_active,
            gapless: self.gapless,
            stream_format,
            output_device_name,
            queue_count,
            queue_duration_seconds,
            notice: self.last_notice.clone(),
            underruns,
            skipped,
            is_radio,
            radio_description,
            radio_pool_count,
        }
    }

    /// Continuous 0.0..=1.0 playback progress across the whole queue (or virtual 74-minute CD in radio mode)
    /// so disc rotation speed does not reset at every track boundary.
    pub fn disc_progress(&self) -> f64 {
        let Some(active_idx) = self.active_queue_index() else {
            return 0.0;
        };
        let pos = self.current_position_seconds();
        let dur = self.current_duration_seconds();
        let nav = self.nav.lock().unwrap();
        compute_disc_progress(&nav.queue, &nav.play_order, active_idx, pos, dur, nav.is_radio())
    }

    fn reopen_current_if_active(&mut self) -> Result<()> {
        let Some(idx) = self.active_queue_index() else {
            return Ok(());
        };
        if self.session.is_none() {
            return Ok(());
        }
        let pos = self.current_position_seconds();
        let playing = self.state == PlaybackState::Playing;
        self.start_or_retarget_index(idx, pos, playing, true)
    }

    fn active_queue_index(&self) -> Option<usize> {
        if let Some(session) = &self.session {
            Some(
                session
                    .shared
                    .active_bank_ref()
                    .active_queue_index
                    .load(Ordering::Acquire),
            )
        } else {
            self.current_index
        }
    }

    fn current_position_seconds(&self) -> f64 {
        let Some(session) = &self.session else {
            return self
                .pending_device_recovery
                .as_ref()
                .map(|r| r.position_seconds)
                .unwrap_or(0.0);
        };
        let bank = session.shared.active_bank_ref();
        let offset = f64::from_bits(bank.track_seek_offset_secs_bits.load(Ordering::Acquire));
        let dur = self.current_duration_seconds();
        let sr = session.stream.format().sample_rate.max(1) as f64;
        let played = bank.frames_played.load(Ordering::Acquire);
        let start = bank.track_start_frame.load(Ordering::Acquire);
        let elapsed = offset + played.saturating_sub(start) as f64 / sr;
        if dur > 0.0 {
            elapsed.min(dur)
        } else {
            elapsed
        }
    }

    fn current_duration_seconds(&self) -> f64 {
        if let Some(session) = &self.session {
            f64::from_bits(
                session
                    .shared
                    .active_bank_ref()
                    .active_duration_bits
                    .load(Ordering::Acquire),
            )
        } else {
            let nav = self.nav.lock().unwrap();
            self.current_index
                .and_then(|i| nav.queue.get(i))
                .map(|t| t.duration_seconds)
                .unwrap_or(0.0)
        }
    }

    fn collect_skipped(&mut self, session: &ActiveSession) {
        let more = session.shared.skipped.lock().unwrap().clone();
        self.skipped.extend(more);
    }

    /// Starts playback at `start_index`, reusing the open audio device in-place whenever
    /// `force_reopen == false` and the track's format is compatible with the open stream.
    fn start_or_retarget_index(
        &mut self,
        start_index: usize,
        seek_seconds: f64,
        auto_play: bool,
        force_reopen: bool,
    ) -> Result<()> {
        // Find the first playable track starting from `start_index`
        let (chosen_idx, mut decoder) = {
            let mut nav = self.nav.lock().unwrap();
            let max_attempts = nav.queue.len().max(1);
            let mut candidate_idx = start_index;
            let mut found = None;

            for attempt in 0..max_attempts {
                let Some(track) = nav.queue.get(candidate_idx).cloned() else {
                    break;
                };
                match SymphoniaDecoder::open(Path::new(&track.path)) {
                    Ok(dec) => {
                        if let Some(pos) = nav.play_order.iter().position(|&i| i == candidate_idx) {
                            nav.decode_order_pos = pos;
                        }
                        found = Some((candidate_idx, dec));
                        break;
                    }
                    Err(e) => {
                        self.skipped.push(SkippedTrack {
                            path: track.path,
                            reason: e.to_string(),
                        });
                        if attempt + 1 >= max_attempts {
                            break;
                        }
                        if let Some((next_i, _)) = nav.next_for_decoder() {
                            candidate_idx = next_i;
                        } else {
                            break;
                        }
                    }
                }
            }

            match found {
                Some(pair) => pair,
                None => {
                    drop(nav);
                    self.stop();
                    self.current_index = None;
                    return Err(Error::Audio("no playable tracks in queue".into()));
                }
            }
        };

        let actual_seek_secs = if seek_seconds > 0.0 {
            let frame = decoder.seek(seek_seconds)?;
            frame as f64 / decoder.format().sample_rate.max(1) as f64
        } else {
            0.0
        };

        let new_format = decoder.format();

        // Can we retarget the existing open audio stream without closing/reopening hardware?
        if !force_reopen {
            if let Some(session) = &mut self.session {
                let opened = session.stream.format();
                let is_excl = session.stream.is_exclusive();
                let compatible = new_format.channels == opened.channels
                    && (!is_excl || new_format.sample_rate == opened.sample_rate);
                if compatible && !session.stop_decoder.load(Ordering::Acquire) {
                    let (tx, rx) = mpsc::sync_channel(1);
                    session.shared.cmd_pending.fetch_add(1, Ordering::AcqRel);
                    let sent = session.cmd_tx.send(DecodeCmd::Retarget {
                        queue_index: chosen_idx,
                        decoder: Box::new(decoder),
                        seek_offset_secs: actual_seek_secs,
                        reply: tx,
                    });
                    if sent.is_err() {
                        session.shared.cmd_pending.fetch_sub(1, Ordering::AcqRel);
                    } else if rx.recv_timeout(Duration::from_secs(2)).is_ok() {
                        self.current_index = Some(chosen_idx);
                        if auto_play {
                            session
                                .shared
                                .fade_out_state
                                .store(FADE_NONE, Ordering::Release);
                            session.stream.play()?;
                            self.state = PlaybackState::Playing;
                        } else {
                            session.stream.pause()?;
                            self.state = PlaybackState::Paused;
                        }
                        return Ok(());
                    }
                    // If retarget failed (e.g. decoder thread exited), re-open decoder below
                    let track_path = self.nav.lock().unwrap().queue[chosen_idx].path.clone();
                    decoder = SymphoniaDecoder::open(Path::new(&track_path))?;
                    if seek_seconds > 0.0 {
                        let _ = decoder.seek(seek_seconds);
                    }
                }
            }
        }

        // Full fresh session open (first play, device/exclusive switch, or exclusive rate change)
        self.stop();
        self.sync_observed_default_device();

        let initial_duration = decoder.duration_seconds();
        let initial_rg = self.nav.lock().unwrap().replay_gain_for(chosen_idx);
        let initial_eq = self.eq_settings.lock().unwrap().clone();
        let initial_norm = *self.norm_settings.lock().unwrap();
        let ring_cap = ((new_format.sample_rate.max(48_000) as usize)
            * (new_format.channels as usize)
            * RING_SECONDS)
            .max(8192);

        let shared = Arc::new(SessionShared {
            banks: [
                RingBank::new(
                    ring_cap,
                    chosen_idx,
                    actual_seek_secs,
                    initial_duration,
                    initial_rg,
                ),
                RingBank::new(
                    ring_cap,
                    chosen_idx,
                    actual_seek_secs,
                    initial_duration,
                    initial_rg,
                ),
            ],
            active_bank: AtomicUsize::new(0),
            consumer_bank: AtomicUsize::new(CONSUMER_IDLE),
            generation: AtomicU64::new(0),
            volume_bits: Arc::clone(&self.volume_bits),
            eq_settings: Arc::clone(&self.eq_settings),
            eq_version: Arc::clone(&self.eq_version),
            norm_settings: Arc::clone(&self.norm_settings),
            norm_version: Arc::clone(&self.norm_version),
            underruns: AtomicU64::new(0),
            cmd_pending: AtomicU64::new(0),
            fade_out_state: AtomicU8::new(FADE_NONE),
            fade_in_requested: AtomicBool::new(false),
            skipped: Mutex::new(Vec::new()),
        });

        let cb_shared = Arc::clone(&shared);
        let stream_channels_arc = Arc::new(AtomicUsize::new(new_format.channels as usize));
        let stream_rate_arc = Arc::new(AtomicU32::new(new_format.sample_rate));
        let cb_channels = Arc::clone(&stream_channels_arc);
        let cb_rate = Arc::clone(&stream_rate_arc);
        let mut last_gen: u64 = 0;
        let mut declick = DeclickProcessor::new(new_format.sample_rate, new_format.channels as usize);
        let mut eq_proc = EqualizerProcessor::new(new_format, &initial_eq);
        let mut seen_eq_ver = self.eq_version.load(Ordering::Acquire);
        let mut cur_eq = initial_eq;
        let mut seen_norm_ver = self.norm_version.load(Ordering::Acquire);
        let mut cur_norm = initial_norm;
        let mut cur_rg = initial_rg;
        let mut seen_rg_bank: usize = 0;
        let mut seen_rg_ver: u64 = 1;
        let mut norm_linear = compute_gain(&cur_norm, &cur_rg).linear as f32;

        let callback = Box::new(move |out: &mut [f32]| {
            let channels = cb_channels.load(Ordering::Relaxed).max(1);
            let sample_rate = cb_rate.load(Ordering::Relaxed).max(1);
            declick.configure(sample_rate, channels);
            eq_proc.reformat(PcmFormat::new(sample_rate, channels as u16, 32), &cur_eq);

            let eq_v = cb_shared.eq_version.load(Ordering::Acquire);
            if eq_v != seen_eq_ver {
                if let Ok(g) = cb_shared.eq_settings.try_lock() {
                    cur_eq = g.clone();
                    eq_proc.update_settings(&cur_eq);
                    seen_eq_ver = eq_v;
                }
            }

            let fo = cb_shared.fade_out_state.load(Ordering::Acquire);
            if fo == FADE_OUT_DONE {
                out.fill(0.0);
                declick.mark_silenced();
                return;
            }
            if fo == FADE_OUT_REQUESTED {
                declick.trigger_fade_out();
            } else {
                declick.reset_from_fade_out();
            }

            // Lock-free bank claim: guarantees the decode thread never recycles this bank
            // while the audio callback is reading from it.
            let bank_idx = loop {
                let idx = cb_shared.active_bank.load(Ordering::Acquire);
                cb_shared.consumer_bank.store(idx, Ordering::SeqCst);
                if cb_shared.active_bank.load(Ordering::SeqCst) == idx {
                    break idx;
                }
            };
            let cur_gen = cb_shared.generation.load(Ordering::Acquire);
            let bank = &cb_shared.banks[bank_idx];

            // Sync live ReplayGain normalization settings / per-track ReplayGain tags (zero locks in steady state)
            let norm_v = cb_shared.norm_version.load(Ordering::Acquire);
            let rg_v = bank.rg_version.load(Ordering::Acquire);
            if norm_v != seen_norm_ver || bank_idx != seen_rg_bank || rg_v != seen_rg_ver {
                let mut changed = false;
                if norm_v != seen_norm_ver {
                    if let Ok(g) = cb_shared.norm_settings.try_lock() {
                        cur_norm = *g;
                        seen_norm_ver = norm_v;
                        changed = true;
                    }
                }
                if bank_idx != seen_rg_bank || rg_v != seen_rg_ver {
                    if let Ok(g) = bank.active_rg.try_lock() {
                        cur_rg = *g;
                        seen_rg_bank = bank_idx;
                        seen_rg_ver = rg_v;
                        changed = true;
                    }
                }
                if changed {
                    norm_linear = compute_gain(&cur_norm, &cur_rg).linear as f32;
                }
            }

            if fo == FADE_NONE {
                if cb_shared.fade_in_requested.swap(false, Ordering::AcqRel) {
                    declick.trigger_fade_in();
                    last_gen = cur_gen;
                } else if cur_gen != last_gen {
                    last_gen = cur_gen;
                    declick.trigger_splice();
                }
            }

            // Completely lock-free SPSC pop (zero mutexes, zero spinning).
            let read = bank.ring.pop_slice(out);
            if read < out.len() {
                out[read..].fill(0.0);
                if !bank.eos_reached.load(Ordering::Acquire) {
                    let eos = bank.eos_frame.load(Ordering::Acquire);
                    let cur = bank.frames_played.load(Ordering::Acquire);
                    if cur + (read / channels) as u64 >= eos {
                        bank.eos_reached.store(true, Ordering::Release);
                    } else if bank.buffered_ready.load(Ordering::Acquire) {
                        cb_shared.underruns.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }

            // Signal chain: ReplayGain -> 10-band EQ -> Master Volume -> De-click
            // Every stage is a pure bit-exact bypass when off / flat / unity!
            if (norm_linear - 1.0).abs() > 1e-6 {
                apply_volume_in_place(&mut out[..read], norm_linear);
            }
            eq_proc.process_in_place(&mut out[..read]);

            let vol = f32::from_bits(cb_shared.volume_bits.load(Ordering::Relaxed));
            apply_volume_in_place(&mut out[..read], vol);

            if declick.process(out) && fo == FADE_OUT_REQUESTED {
                cb_shared
                    .fade_out_state
                    .store(FADE_OUT_DONE, Ordering::Release);
            }

            let frames_read = (read / channels) as u64;
            let new_played = bank
                .frames_played
                .fetch_add(frames_read, Ordering::AcqRel)
                + frames_read;

            let mut next_b = bank.next_boundary_frame.load(Ordering::Acquire);
            if new_played >= next_b {
                if let Ok(mut tl) = bank.timeline.try_lock() {
                    while let Some(front) = tl.boundaries.front() {
                        if new_played >= front.at_stream_frame {
                            let b = tl.boundaries.pop_front().unwrap();
                            bank.active_queue_index
                                .store(b.queue_index, Ordering::Release);
                            bank.track_start_frame
                                .store(b.at_stream_frame, Ordering::Release);
                            bank.track_seek_offset_secs_bits
                                .store(0.0_f64.to_bits(), Ordering::Release);
                            bank.active_duration_bits
                                .store(b.duration_seconds.to_bits(), Ordering::Release);
                            cur_rg = b.replay_gain;
                            norm_linear = compute_gain(&cur_norm, &cur_rg).linear as f32;
                            if let Ok(mut rg_guard) = bank.active_rg.try_lock() {
                                *rg_guard = b.replay_gain;
                                let v = bank.rg_version.fetch_add(1, Ordering::AcqRel) + 1;
                                seen_rg_ver = v;
                            }
                        } else {
                            break;
                        }
                    }
                    next_b = tl
                        .boundaries
                        .front()
                        .map(|b| b.at_stream_frame)
                        .unwrap_or(u64::MAX);
                    bank.next_boundary_frame.store(next_b, Ordering::Release);
                }
            }

            let eos = bank.eos_frame.load(Ordering::Acquire);
            if new_played >= eos {
                bank.eos_reached.store(true, Ordering::Release);
            }

            cb_shared
                .consumer_bank
                .store(CONSUMER_IDLE, Ordering::Release);
        });

        let mut stream = self.provider.open_stream(
            new_format,
            self.device_name.as_deref(),
            self.exclusive,
            callback,
        )?;
        let opened_format = stream.format();
        let is_exclusive = stream.is_exclusive();
        self.last_notice = stream.notice();
        stream_channels_arc.store(opened_format.channels as usize, Ordering::Release);
        stream_rate_arc.store(opened_format.sample_rate, Ordering::Release);

        let stop_decoder = Arc::new(AtomicBool::new(false));
        let (cmd_tx, cmd_rx) = mpsc::channel::<DecodeCmd>();
        let dec_stop = Arc::clone(&stop_decoder);
        let dec_shared = Arc::clone(&shared);
        let dec_nav = Arc::clone(&self.nav);
        let gapless = self.gapless;

        let decoder_thread = thread::Builder::new()
            .name("musicspin-decode".into())
            .spawn(move || {
                decode_loop(
                    decoder,
                    opened_format,
                    is_exclusive,
                    gapless,
                    dec_stop,
                    cmd_rx,
                    dec_shared,
                    dec_nav,
                );
            })
            .map_err(|e| Error::Audio(format!("cannot spawn decode thread: {e}")))?;

        // Wait briefly (up to 40 ms) until the first decoded chunk is ready in the ring buffer
        for _ in 0..40 {
            if shared.active_bank_ref().buffered_ready.load(Ordering::Acquire) {
                break;
            }
            thread::sleep(Duration::from_millis(1));
        }

        if auto_play {
            stream.play()?;
            self.state = PlaybackState::Playing;
        } else {
            self.state = PlaybackState::Paused;
        }

        self.current_index = Some(chosen_idx);
        self.session = Some(ActiveSession {
            stream,
            stop_decoder,
            cmd_tx,
            decoder_thread: Some(decoder_thread),
            shared,
        });
        Ok(())
    }
}

fn fade_out_and_wait(session: &ActiveSession, is_playing: bool) {
    if !is_playing {
        return;
    }
    session
        .shared
        .fade_out_state
        .store(FADE_OUT_REQUESTED, Ordering::Release);
    if !session.stream.supports_fade_wait() || session.stream.is_invalidated() {
        return;
    }
    for _ in 0..25 {
        if session.shared.fade_out_state.load(Ordering::Acquire) == FADE_OUT_DONE {
            break;
        }
        thread::sleep(Duration::from_millis(1));
    }
}

#[allow(clippy::too_many_arguments)]
fn decode_loop(
    mut decoder: SymphoniaDecoder,
    stream_format: PcmFormat,
    is_exclusive: bool,
    gapless: bool,
    stop: Arc<AtomicBool>,
    cmd_rx: mpsc::Receiver<DecodeCmd>,
    shared: Arc<SessionShared>,
    nav: Arc<Mutex<QueueNavigator>>,
) {
    let out_channels = stream_format.channels as usize;
    let mut source_format = decoder.format();
    let mut resampler = StreamResampler::new(
        source_format.sample_rate,
        stream_format.sample_rate,
        out_channels,
    )
    .ok();

    let mut raw_buf = Vec::<f32>::with_capacity(8192);
    let mut out_buf = Vec::<f32>::with_capacity(8192);
    let mut active_bank_idx: usize = shared.active_bank.load(Ordering::Acquire);
    let mut total_pushed_frames: u64 = 0;
    let mut finished_stream = false;

    loop {
        if stop.load(Ordering::Acquire) {
            return;
        }

        // Check for Seek / Retarget / Stop commands (block briefly when idle at EOS).
        let cmd = if finished_stream {
            match cmd_rx.recv_timeout(Duration::from_millis(10)) {
                Ok(c) => Some(c),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
        } else {
            cmd_rx.try_recv().ok()
        };

        if let Some(c) = cmd {
            match c {
                DecodeCmd::Stop => return,
                DecodeCmd::Seek { seconds, reply } => {
                    shared.cmd_pending.fetch_sub(1, Ordering::AcqRel);
                    let res = decoder.seek(seconds).map(|frame| {
                        frame as f64 / decoder.format().sample_rate.max(1) as f64
                    });
                    match res {
                        Ok(actual_secs) => {
                            if let Some(r) = &mut resampler {
                                r.reset();
                            }
                            let cur_queue_idx = shared.banks[active_bank_idx]
                                .active_queue_index
                                .load(Ordering::Acquire);
                            let cur_dur = decoder.duration_seconds();
                            let cur_rg = nav.lock().unwrap().replay_gain_for(cur_queue_idx);
                            let next_bank_idx = prepare_inactive_bank(
                                &shared,
                                active_bank_idx,
                                cur_queue_idx,
                                actual_secs,
                                cur_dur,
                                cur_rg,
                            );
                            total_pushed_frames = 0;
                            finished_stream = false;

                            // Pre-fill fresh post-seek audio into the inactive bank BEFORE
                            // swapping, so the audio callback switches directly to populated
                            // samples with zero underrun and zero lock contention.
                            prefill_after_reset(
                                &mut decoder,
                                source_format,
                                out_channels,
                                &mut resampler,
                                &mut raw_buf,
                                &mut out_buf,
                                &shared.banks[next_bank_idx],
                                &mut total_pushed_frames,
                            );
                            publish_bank(&shared, next_bank_idx);
                            active_bank_idx = next_bank_idx;
                            let _ = reply.send(Ok(actual_secs));
                        }
                        Err(e) => {
                            let _ = reply.send(Err(e));
                        }
                    }
                    continue;
                }
                DecodeCmd::Retarget {
                    queue_index,
                    decoder: new_dec,
                    seek_offset_secs,
                    reply,
                } => {
                    shared.cmd_pending.fetch_sub(1, Ordering::AcqRel);
                    decoder = *new_dec;
                    source_format = decoder.format();
                    resampler = StreamResampler::new(
                        source_format.sample_rate,
                        stream_format.sample_rate,
                        out_channels,
                    )
                    .ok();
                    let next_rg = nav.lock().unwrap().replay_gain_for(queue_index);
                    let next_bank_idx = prepare_inactive_bank(
                        &shared,
                        active_bank_idx,
                        queue_index,
                        seek_offset_secs,
                        decoder.duration_seconds(),
                        next_rg,
                    );
                    total_pushed_frames = 0;
                    finished_stream = false;

                    prefill_after_reset(
                        &mut decoder,
                        source_format,
                        out_channels,
                        &mut resampler,
                        &mut raw_buf,
                        &mut out_buf,
                        &shared.banks[next_bank_idx],
                        &mut total_pushed_frames,
                    );
                    publish_bank(&shared, next_bank_idx);
                    active_bank_idx = next_bank_idx;
                    let _ = reply.send(());
                    continue;
                }
            }
        }

        if finished_stream {
            continue;
        }

        let bank = &shared.banks[active_bank_idx];
        raw_buf.clear();
        match decoder.read_packet(&mut raw_buf) {
            Ok(0) => {
                if let Some(r) = &mut resampler {
                    out_buf.clear();
                    if r.flush(&mut out_buf).is_ok() && !out_buf.is_empty() {
                        if !push_all_interruptible(&out_buf, &stop, &shared, bank) {
                            continue;
                        }
                        total_pushed_frames += (out_buf.len() / out_channels) as u64;
                    }
                }

                let mut opened_next = None;
                let max_skips = nav.lock().unwrap().queue.len().max(1);
                for _ in 0..max_skips {
                    let next_item = nav.lock().unwrap().next_for_decoder();
                    let Some((next_idx, next_track)) = next_item else {
                        break;
                    };
                    match SymphoniaDecoder::open(Path::new(&next_track.path)) {
                        Ok(next_dec) => {
                            opened_next = Some((next_idx, next_dec));
                            break;
                        }
                        Err(e) => {
                            shared.skipped.lock().unwrap().push(SkippedTrack {
                                path: next_track.path,
                                reason: e.to_string(),
                            });
                        }
                    }
                }

                let Some((next_idx, next_dec)) = opened_next else {
                    bank.eos_frame.store(total_pushed_frames, Ordering::Release);
                    bank.buffered_ready.store(true, Ordering::Release);
                    finished_stream = true;
                    continue;
                };

                let next_fmt = next_dec.format();
                let can_gapless = gapless
                    && next_fmt.channels == stream_format.channels
                    && (!is_exclusive || next_fmt.matches_gapless(&source_format));

                if can_gapless {
                    let next_dur = next_dec.duration_seconds();
                    let next_rg = nav.lock().unwrap().replay_gain_for(next_idx);
                    {
                        let mut tl = bank.timeline.lock().unwrap();
                        tl.boundaries.push_back(TrackBoundary {
                            at_stream_frame: total_pushed_frames,
                            queue_index: next_idx,
                            duration_seconds: next_dur,
                            replay_gain: next_rg,
                        });
                        if let Some(front) = tl.boundaries.front() {
                            bank.next_boundary_frame
                                .store(front.at_stream_frame, Ordering::Release);
                        }
                    }
                    decoder = next_dec;
                    if next_fmt.sample_rate != source_format.sample_rate {
                        resampler = StreamResampler::new(
                            next_fmt.sample_rate,
                            stream_format.sample_rate,
                            out_channels,
                        )
                        .ok();
                    } else if let Some(r) = &mut resampler {
                        r.reset();
                    }
                    source_format = next_fmt;
                    continue;
                } else {
                    bank.timeline.lock().unwrap().pending_reopen = Some(next_idx);
                    bank.eos_frame.store(total_pushed_frames, Ordering::Release);
                    bank.buffered_ready.store(true, Ordering::Release);
                    finished_stream = true;
                    continue;
                }
            }
            Ok(_) => {
                out_buf.clear();
                let converted = adapt_channels(&raw_buf, source_format.channels as usize, out_channels);
                if let Some(r) = &mut resampler {
                    if r.process_interleaved(&converted, &mut out_buf).is_err() {
                        out_buf.extend_from_slice(&converted);
                    }
                } else {
                    out_buf.extend_from_slice(&converted);
                }

                if !out_buf.is_empty() {
                    if !push_all_interruptible(&out_buf, &stop, &shared, bank) {
                        continue;
                    }
                    total_pushed_frames += (out_buf.len() / out_channels) as u64;
                    bank.buffered_ready.store(true, Ordering::Release);
                }
            }
            Err(_) => {
                bank.eos_frame.store(total_pushed_frames, Ordering::Release);
                bank.buffered_ready.store(true, Ordering::Release);
                finished_stream = true;
            }
        }
    }
}

/// Waits (almost always 0 iterations) until the audio callback is not inside the inactive bank,
/// then clears and initializes it for a lock-free double-buffered swap.
fn prepare_inactive_bank(
    shared: &SessionShared,
    cur_bank_idx: usize,
    queue_index: usize,
    seek_offset_secs: f64,
    duration_secs: f64,
    rg: TrackReplayGain,
) -> usize {
    let next = 1 - cur_bank_idx;
    while shared.consumer_bank.load(Ordering::SeqCst) == next {
        std::hint::spin_loop();
    }
    shared.banks[next].reset(queue_index, seek_offset_secs, duration_secs, rg);
    next
}

fn publish_bank(shared: &SessionShared, next_bank_idx: usize) {
    shared.active_bank.store(next_bank_idx, Ordering::SeqCst);
    shared.generation.fetch_add(1, Ordering::AcqRel);
}

#[allow(clippy::too_many_arguments)]
fn prefill_after_reset(
    decoder: &mut SymphoniaDecoder,
    source_format: PcmFormat,
    out_channels: usize,
    resampler: &mut Option<StreamResampler>,
    raw_buf: &mut Vec<f32>,
    out_buf: &mut Vec<f32>,
    bank: &RingBank,
    total_pushed_frames: &mut u64,
) {
    // Decode just enough packets (typically 1-2, <0.5 ms from RAM) to seed the fresh ring bank.
    for _ in 0..8 {
        raw_buf.clear();
        out_buf.clear();
        match decoder.read_packet(raw_buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                let converted =
                    adapt_channels(raw_buf, source_format.channels as usize, out_channels);
                if let Some(r) = resampler.as_mut() {
                    if r.process_interleaved(&converted, out_buf).is_err() {
                        out_buf.extend_from_slice(&converted);
                    }
                } else {
                    out_buf.extend_from_slice(&converted);
                }
                if !out_buf.is_empty() {
                    let pushed = bank.ring.push_slice(out_buf);
                    *total_pushed_frames += (pushed / out_channels) as u64;
                    bank.buffered_ready.store(true, Ordering::Release);
                    break;
                }
            }
        }
    }
}

pub(crate) fn adapt_channels(input: &[f32], in_ch: usize, out_ch: usize) -> Vec<f32> {
    if in_ch == out_ch {
        return input.to_vec();
    }
    let frames = input.len() / in_ch.max(1);
    let mut out = Vec::with_capacity(frames * out_ch);
    for f in 0..frames {
        let base = f * in_ch;
        if in_ch == 1 && out_ch == 2 {
            let s = input[base];
            out.push(s);
            out.push(s);
        } else if in_ch == 2 && out_ch == 1 {
            out.push((input[base] + input[base + 1]) * 0.5);
        } else {
            for c in 0..out_ch {
                out.push(input[base + (c % in_ch)]);
            }
        }
    }
    out
}

/// Pushes samples to the lock-free ring buffer, yielding immediately if `stop` is raised or a new
/// control command (`Seek`/`Retarget`) arrives — preventing stalls when paused with a full buffer.
fn push_all_interruptible(
    mut slice: &[f32],
    stop: &AtomicBool,
    shared: &SessionShared,
    bank: &RingBank,
) -> bool {
    while !slice.is_empty() {
        if stop.load(Ordering::Acquire) || shared.cmd_pending.load(Ordering::Acquire) > 0 {
            return false;
        }
        let pushed = bank.ring.push_slice(slice);
        slice = &slice[pushed..];
        if !slice.is_empty() {
            thread::sleep(Duration::from_millis(1));
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::decoder::test_wav::write_pcm16_wav;
    use crate::audio::output::{CaptureAudioProvider, NullAudioProvider};
    use crate::db::album_key;

    fn make_track_record(id: &str, path: &Path, sample_rate: i32, duration_secs: f64) -> TrackRecord {
        TrackRecord {
            id: id.into(),
            path: path.to_string_lossy().to_string(),
            path_key: path.to_string_lossy().to_lowercase(),
            folder_id: "f1".into(),
            title: id.into(),
            artist: "Test Artist".into(),
            album_artist: "Test Artist".into(),
            album: "Test Album".into(),
            album_id: album_key("Test Artist", "Test Album"),
            track_number: Some(1),
            disc_number: Some(1),
            year: Some(2024),
            genre: Some("Test".into()),
            duration_seconds: duration_secs,
            format: "wav".into(),
            sample_rate,
            bits_per_sample: Some(16),
            bitrate_kbps: Some(1411),
            channels: 2,
            is_lossless: true,
            is_hi_res: sample_rate > 48_000,
            has_embedded_cover: false,
            replaygain_track_gain: None,
            replaygain_track_peak: None,
            replaygain_album_gain: None,
            replaygain_album_peak: None,
            size_bytes: 1024,
            modified_utc: 1,
        }
    }

    fn wait_for_buffer(engine: &PlaybackEngine) {
        for _ in 0..80 {
            if let Some(s) = &engine.session {
                if s.shared.active_bank_ref().buffered_ready.load(Ordering::Acquire) {
                    return;
                }
            }
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn wait_for_eos_queued(engine: &PlaybackEngine) {
        for _ in 0..80 {
            if let Some(s) = &engine.session {
                if s.shared.active_bank_ref().eos_frame.load(Ordering::Acquire) != u64::MAX {
                    return;
                }
            }
            thread::sleep(Duration::from_millis(3));
        }
    }

    #[test]
    fn gapless_playback_joins_matching_tracks_with_zero_silent_gap() {
        let tmp = tempfile::tempdir().unwrap();
        let p1 = tmp.path().join("t1.wav");
        let p2 = tmp.path().join("t2.wav");

        write_pcm16_wav(&p1, 44_100, 2, &vec![8192i16; 1000]);
        write_pcm16_wav(&p2, 44_100, 2, &vec![-8192i16; 1000]);

        let cap = CaptureAudioProvider::new();
        let mut engine = PlaybackEngine::new(Arc::new(cap.clone()));
        let tracks = vec![
            make_track_record("t1", &p1, 44_100, 500.0 / 44_100.0),
            make_track_record("t2", &p2, 44_100, 500.0 / 44_100.0),
        ];

        engine.load_queue(tracks, 0, true).unwrap();
        wait_for_eos_queued(&engine);

        let mut rendered = Vec::new();
        for _ in 0..10 {
            rendered.extend(cap.pull_frames(100));
        }
        assert_eq!(rendered.len(), 2000);
        assert!(rendered[..1000].iter().all(|&s| (s - 0.25).abs() < 1e-4));
        assert!(rendered[1000..2000].iter().all(|&s| (s + 0.25).abs() < 1e-4));
        assert_eq!(cap.opened_formats().len(), 1);

        let status = engine.status();
        assert_eq!(status.state, PlaybackState::Stopped);
        assert_eq!(status.current_index, Some(1));
        assert_eq!(status.underruns, 0);
    }

    #[test]
    fn in_place_seek_never_reopens_audio_device_and_flushes_stale_samples() {
        let tmp = tempfile::tempdir().unwrap();
        let p1 = tmp.path().join("long.wav");
        // 4 seconds at 1000 Hz stereo: sec 0..2 = +16384 (+0.5), sec 2..4 = -16384 (-0.5)
        let mut samples = Vec::with_capacity(8000);
        samples.extend(std::iter::repeat_n(16384i16, 4000));
        samples.extend(std::iter::repeat_n(-16384i16, 4000));
        write_pcm16_wav(&p1, 1000, 2, &samples);

        let cap = CaptureAudioProvider::new();
        let mut engine = PlaybackEngine::new(Arc::new(cap.clone()));
        engine.set_exclusive(true).unwrap();
        engine
            .load_queue(vec![make_track_record("t1", &p1, 1000, 4.0)], 0, true)
            .unwrap();
        wait_for_buffer(&engine);

        // Initial audio is +0.5
        let first = cap.pull_frames(100);
        assert!(first.iter().all(|&s| (s - 0.5).abs() < 1e-3));

        // Jump forward into negative half (2.5s): first 5 ms (5 frames = 10 stereo samples at 1 kHz)
        // smoothly crossfade from +0.5 to -0.5 to eliminate pops, then every remaining frame is exact -0.5
        // with ZERO silent flush callback gap!
        let ramp_samples = declick_frames_for_rate(1000) * 2;
        engine.seek(2.5).unwrap();
        let after_fwd = cap.pull_frames(100);
        assert!(after_fwd[0] < 0.5 && after_fwd[0] > 0.0, "expected smooth splice start, got {}", after_fwd[0]);
        assert!(after_fwd[ramp_samples..].iter().all(|&s| (s + 0.5).abs() < 1e-3));

        // Jump backward into positive half (0.5s): smooth 5 ms splice from -0.5 -> +0.5, then exact +0.5
        engine.seek(0.5).unwrap();
        let after_back = cap.pull_frames(100);
        assert!(after_back[0] > -0.5 && after_back[0] < 0.0, "expected smooth splice start, got {}", after_back[0]);
        assert!(after_back[ramp_samples..].iter().all(|&s| (s - 0.5).abs() < 1e-3));

        // Critical invariant: audio device was opened ONLY ONCE across all seeks!
        assert_eq!(cap.opened_formats().len(), 1);
    }

    #[test]
    fn in_place_seek_works_instantly_while_paused_with_full_ring_buffer() {
        let tmp = tempfile::tempdir().unwrap();
        let p1 = tmp.path().join("full.wav");
        // 4 seconds at 48 kHz stereo (> 2s ring buffer capacity so decode_loop blocks on full ring!)
        // Sec 0..2 = +16384 (+0.5), Sec 2..4 = -16384 (-0.5)
        let half_samples = 48_000 * 2 * 2;
        let mut samples = Vec::with_capacity(half_samples * 2);
        samples.extend(std::iter::repeat_n(16384i16, half_samples));
        samples.extend(std::iter::repeat_n(-16384i16, half_samples));
        write_pcm16_wav(&p1, 48_000, 2, &samples);

        let cap = CaptureAudioProvider::new();
        let mut engine = PlaybackEngine::new(Arc::new(cap.clone()));
        engine.set_exclusive(true).unwrap();
        // Load PAUSED so the ring buffer fills to 100% capacity with zero audio pulls
        engine
            .load_queue(vec![make_track_record("full", &p1, 48_000, 4.0)], 0, false)
            .unwrap();
        // Give decode thread time to completely fill the 2-second ring buffer
        thread::sleep(Duration::from_millis(40));

        // Rapid back-to-back seeks while paused must return fast (< 500ms total, zero timeout)
        let started = std::time::Instant::now();
        engine.seek(2.5).unwrap();
        assert!((engine.status().position_seconds - 2.5).abs() < 0.05);
        engine.seek(0.5).unwrap();
        assert!((engine.status().position_seconds - 0.5).abs() < 0.05);
        engine.seek(3.0).unwrap();
        assert!((engine.status().position_seconds - 3.0).abs() < 0.05);
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "paused seeks took too long: {:?}",
            started.elapsed()
        );

        // Resume and verify the VERY FIRST pull renders strictly from 3.0s (-0.5) with zero stale or silent gap
        engine.play().unwrap();
        let resumed = cap.pull_frames(256);
        assert!(resumed.iter().all(|&s| (s + 0.5).abs() < 1e-3));
        assert_eq!(cap.opened_formats().len(), 1);
    }

    #[test]
    fn switching_same_format_tracks_reuses_open_audio_device() {
        let tmp = tempfile::tempdir().unwrap();
        let p1 = tmp.path().join("a.wav");
        let p2 = tmp.path().join("b.wav");
        write_pcm16_wav(&p1, 44_100, 2, &vec![8192i16; 8820]);
        write_pcm16_wav(&p2, 44_100, 2, &vec![-8192i16; 8820]);

        let cap = CaptureAudioProvider::new();
        let mut engine = PlaybackEngine::new(Arc::new(cap.clone()));
        engine.set_exclusive(true).unwrap();
        engine
            .load_queue(
                vec![
                    make_track_record("a", &p1, 44_100, 0.1),
                    make_track_record("b", &p2, 44_100, 0.1),
                ],
                0,
                true,
            )
            .unwrap();
        wait_for_buffer(&engine);

        engine.select_index(1, true).unwrap();
        let s2 = cap.pull_frames(100);
        assert!(s2.iter().all(|&s| (s + 0.25).abs() < 1e-3));

        // Same 44.1 kHz / 2ch format -> device was NEVER reopened!
        assert_eq!(cap.opened_formats().len(), 1);
    }

    #[test]
    fn exclusive_format_change_reopens_device_at_new_native_rate() {
        let tmp = tempfile::tempdir().unwrap();
        let p1 = tmp.path().join("44k.wav");
        let p2 = tmp.path().join("96k.wav");
        write_pcm16_wav(&p1, 44_100, 2, &vec![4096i16; 400]);
        write_pcm16_wav(&p2, 96_000, 2, &vec![-4096i16; 400]);

        let cap = CaptureAudioProvider::new();
        let mut engine = PlaybackEngine::new(Arc::new(cap.clone()));
        engine.set_exclusive(true).unwrap();

        let tracks = vec![
            make_track_record("t1", &p1, 44_100, 200.0 / 44_100.0),
            make_track_record("t2", &p2, 96_000, 200.0 / 96_000.0),
        ];
        engine.load_queue(tracks, 0, true).unwrap();
        wait_for_eos_queued(&engine);

        cap.pull_frames(200);
        engine.poll().unwrap();
        wait_for_eos_queued(&engine);

        let opened = cap.opened_formats();
        assert_eq!(opened.len(), 2);
        assert_eq!(opened[0].0.sample_rate, 44_100);
        assert!(opened[0].1);
        assert_eq!(opened[1].0.sample_rate, 96_000);
        assert!(opened[1].1);

        let samples2 = cap.pull_frames(200);
        assert!(samples2.iter().all(|&s| (s + 0.125).abs() < 1e-4));
    }

    #[test]
    fn exclusive_refusal_falls_back_to_shared_with_notice() {
        let tmp = tempfile::tempdir().unwrap();
        let p1 = tmp.path().join("t1.wav");
        write_pcm16_wav(&p1, 44_100, 2, &vec![1000i16; 400]);

        let cap = CaptureAudioProvider::with_shared_rate(48_000).with_refuse_exclusive();
        let mut engine = PlaybackEngine::new(Arc::new(cap));
        engine.set_exclusive(true).unwrap();
        engine
            .load_queue(vec![make_track_record("t1", &p1, 44_100, 0.01)], 0, true)
            .unwrap();

        let st = engine.status();
        assert!(st.exclusive_requested);
        assert!(!st.exclusive_active);
        assert!(st.is_exclusive_refused());
        assert!(matches!(
            st.notice,
            Some(OutputNotice::ExclusiveFellBackToShared { .. })
        ));
        assert_eq!(st.stream_format.unwrap().sample_rate, 48_000);

        // Turning Exclusive off clears the refused state & notice
        engine.set_exclusive(false).unwrap();
        let st_off = engine.status();
        assert!(!st_off.is_exclusive_refused());
        assert!(st_off.notice.is_none());
    }

    #[test]
    fn skips_corrupt_mid_queue_and_errors_when_all_tracks_unplayable() {
        let tmp = tempfile::tempdir().unwrap();
        let good1 = tmp.path().join("g1.wav");
        let bad = tmp.path().join("bad.flac");
        let good2 = tmp.path().join("g2.wav");
        write_pcm16_wav(&good1, 44_100, 2, &vec![8192i16; 400]);
        std::fs::write(&bad, b"corrupt flac bytes").unwrap();
        write_pcm16_wav(&good2, 44_100, 2, &vec![-8192i16; 400]);

        let cap = CaptureAudioProvider::new();
        let mut engine = PlaybackEngine::new(Arc::new(cap.clone()));
        engine
            .load_queue(
                vec![
                    make_track_record("g1", &good1, 44_100, 0.01),
                    make_track_record("bad", &bad, 44_100, 0.01),
                    make_track_record("g2", &good2, 44_100, 0.01),
                ],
                0,
                true,
            )
            .unwrap();
        wait_for_eos_queued(&engine);

        let rendered = cap.pull_frames(400);
        assert!(rendered[..400].iter().all(|&s| (s - 0.25).abs() < 1e-4));
        assert!(rendered[400..800].iter().all(|&s| (s + 0.25).abs() < 1e-4));

        let st = engine.status();
        assert_eq!(st.skipped.len(), 1);
        assert!(st.skipped[0].path.ends_with("bad.flac"));

        let err = engine.load_queue(vec![make_track_record("bad", &bad, 44_100, 0.01)], 0, true);
        assert!(err.is_err());
        assert_eq!(engine.status().state, PlaybackState::Stopped);
    }

    #[test]
    fn pause_resume_seek_volume_and_radio_lifecycle() {
        let tmp = tempfile::tempdir().unwrap();
        let p1 = tmp.path().join("long.wav");
        let mut samples = Vec::with_capacity(4000);
        samples.extend(std::iter::repeat_n(16384i16, 2000));
        samples.extend(std::iter::repeat_n(-16384i16, 2000));
        write_pcm16_wav(&p1, 1000, 2, &samples);

        let cap = CaptureAudioProvider::new();
        let mut engine = PlaybackEngine::new(Arc::new(cap.clone()));
        let t1 = make_track_record("t1", &p1, 1000, 2.0);

        engine
            .start_radio(vec![t1.clone()], RadioFilter::default(), HashSet::new(), true)
            .unwrap();
        assert!(engine.status().is_radio);
        engine.set_shuffle(true);
        assert!(!engine.status().shuffle);

        engine.set_volume(0.5);
        wait_for_buffer(&engine);
        let first = cap.pull_frames(100);
        assert!(first.iter().all(|&s| (s - 0.25).abs() < 1e-3));

        engine.pause().unwrap();
        assert_eq!(engine.status().state, PlaybackState::Paused);
        assert!(cap.pull_frames(100).is_empty());

        engine.play().unwrap();
        let target = engine.seek_syntax("1.2").unwrap();
        assert!((target - 1.2).abs() < 0.01);
        let after_seek = cap.pull_frames(100);
        let ramp_samples = declick_frames_for_rate(1000) * 2;
        // First 5 ms ramps smoothly from 0.0 -> -0.25 after resume; steady state is exact -0.25
        assert!(after_seek[0] < 0.0 && after_seek[0] > -0.25);
        assert!(after_seek[ramp_samples..].iter().all(|&s| (s + 0.25).abs() < 1e-3));

        engine.end_radio();
        assert!(!engine.status().is_radio);
    }

    #[test]
    fn repeat_modes_next_prev_and_out_of_bounds_select() {
        let tmp = tempfile::tempdir().unwrap();
        let p1 = tmp.path().join("a.wav");
        let p2 = tmp.path().join("b.wav");
        write_pcm16_wav(&p1, 1000, 2, &vec![4000i16; 10_000]);
        write_pcm16_wav(&p2, 1000, 2, &vec![-4000i16; 10_000]);

        let cap = CaptureAudioProvider::new();
        let mut engine = PlaybackEngine::new(Arc::new(cap.clone()));
        let tracks = vec![
            make_track_record("a", &p1, 1000, 5.0),
            make_track_record("b", &p2, 1000, 5.0),
        ];

        engine.load_queue(tracks, 0, true).unwrap();
        assert!(engine.select_index(99, true).is_err());

        engine.set_repeat(RepeatMode::All);
        engine.next().unwrap();
        assert_eq!(engine.status().current_index, Some(1));
        engine.next().unwrap();
        assert_eq!(engine.status().current_index, Some(0));
        engine.prev().unwrap();
        assert_eq!(engine.status().current_index, Some(1));

        engine.seek(4.0).unwrap();
        assert!(engine.status().position_seconds >= 3.9);
        engine.prev().unwrap();
        assert_eq!(engine.status().current_index, Some(1));
        assert!(engine.status().position_seconds < 0.2);

        engine.set_repeat(RepeatMode::Off);
        engine.next().unwrap();
        assert_eq!(engine.status().state, PlaybackState::Stopped);
    }

    #[test]
    fn gapless_off_reopens_stream_between_matching_tracks() {
        let tmp = tempfile::tempdir().unwrap();
        let p1 = tmp.path().join("t1.wav");
        let p2 = tmp.path().join("t2.wav");
        write_pcm16_wav(&p1, 44_100, 2, &vec![4000i16; 400]);
        write_pcm16_wav(&p2, 44_100, 2, &vec![-4000i16; 400]);

        let cap = CaptureAudioProvider::new();
        let mut engine = PlaybackEngine::new(Arc::new(cap.clone()));
        engine.set_gapless(false);
        engine
            .load_queue(
                vec![
                    make_track_record("t1", &p1, 44_100, 0.01),
                    make_track_record("t2", &p2, 44_100, 0.01),
                ],
                0,
                true,
            )
            .unwrap();
        wait_for_eos_queued(&engine);

        cap.pull_frames(200);
        engine.poll().unwrap();
        wait_for_eos_queued(&engine);
        assert_eq!(cap.opened_formats().len(), 2);
        assert_eq!(engine.status().current_index, Some(1));
    }

    #[test]
    fn shared_mode_resampling_and_mono_adaptation_render_cleanly() {
        let tmp = tempfile::tempdir().unwrap();
        let mono_44k = tmp.path().join("mono.wav");
        write_pcm16_wav(&mono_44k, 44_100, 1, &vec![8192i16; 8_820]);

        let cap = CaptureAudioProvider::with_shared_rate(48_000);
        let mut engine = PlaybackEngine::new(Arc::new(cap.clone()));
        let mut rec = make_track_record("mono", &mono_44k, 44_100, 0.2);
        rec.channels = 1;
        engine.load_queue(vec![rec], 0, true).unwrap();
        wait_for_eos_queued(&engine);

        let rendered = cap.pull_frames(4_800);
        assert!(!rendered.is_empty());
        let pos = engine.status().position_seconds;
        assert!((pos - 0.1).abs() < 0.02, "expected ~0.1s elapsed, got {pos}");
    }

    #[test]
    fn channel_adaptation_handles_mono_stereo_and_multichannel() {
        assert_eq!(adapt_channels(&[0.5, -0.5], 1, 2), vec![0.5, 0.5, -0.5, -0.5]);
        assert_eq!(adapt_channels(&[1.0, 0.0, -1.0, 1.0], 2, 1), vec![0.5, 0.0]);
        assert_eq!(adapt_channels(&[0.1, 0.2], 2, 2), vec![0.1, 0.2]);
        assert_eq!(adapt_channels(&[0.1, 0.2, 0.3, 0.4], 4, 2), vec![0.1, 0.2]);
    }

    #[test]
    fn pcm_ring_handles_wraparound_capacity_and_clear() {
        let ring = PcmRing::new(6);
        assert_eq!(ring.push_slice(&[1.0, 2.0, 3.0, 4.0]), 4);
        let mut out = [0.0; 3];
        assert_eq!(ring.pop_slice(&mut out), 3);
        assert_eq!(out, [1.0, 2.0, 3.0]);

        // Wrap around the end of the internal buffer
        assert_eq!(ring.push_slice(&[5.0, 6.0, 7.0, 8.0, 9.0, 10.0]), 5);
        assert_eq!(ring.vacant(), 0);
        let mut all = [0.0; 6];
        assert_eq!(ring.pop_slice(&mut all), 6);
        assert_eq!(all, [4.0, 5.0, 6.0, 7.0, 8.0, 9.0]);

        ring.push_slice(&[42.0, 43.0]);
        ring.clear();
        assert_eq!(ring.vacant(), 6);
        assert_eq!(ring.pop_slice(&mut out), 0);
    }

    #[test]
    fn lock_free_pcm_ring_concurrent_spsc_transfers_exact_stream() {
        let ring = Arc::new(PcmRing::new(64));
        let total = 100_000usize;

        let prod_ring = Arc::clone(&ring);
        let producer = thread::spawn(move || {
            let mut next = 0usize;
            let mut chunk = [0.0_f32; 37];
            while next < total {
                let n = chunk.len().min(total - next);
                for (i, slot) in chunk[..n].iter_mut().enumerate() {
                    *slot = (next + i) as f32;
                }
                let mut pushed = 0;
                while pushed < n {
                    pushed += prod_ring.push_slice(&chunk[pushed..n]);
                    if pushed < n {
                        std::hint::spin_loop();
                    }
                }
                next += n;
            }
        });

        let mut received = 0usize;
        let mut out = [0.0_f32; 29];
        while received < total {
            let n = ring.pop_slice(&mut out);
            for &val in &out[..n] {
                assert_eq!(val, received as f32);
                received += 1;
            }
            if n == 0 {
                std::hint::spin_loop();
            }
        }
        producer.join().unwrap();
        assert_eq!(received, total);
    }

    #[test]
    fn declick_processor_ramps_smoothly_and_bypasses_when_idle() {
        // 1000 Hz stereo -> 5 ms = 5 frames
        let mut dc = DeclickProcessor::new(1000, 2);
        assert_eq!(dc.total_frames, 5);

        // Idle mode is 100% bit-exact pass-through
        let mut idle_buf = vec![0.75_f32; 20];
        assert!(!dc.process(&mut idle_buf));
        assert!(idle_buf.iter().all(|&s| s == 0.75));

        // Splice from +0.75 to -0.75 ramps monotonically over 5 frames then passes exact -0.75
        dc.trigger_splice();
        let mut splice_buf = vec![-0.75_f32; 20];
        assert!(!dc.process(&mut splice_buf));
        let mut prev = 0.75_f32;
        for f in 0..5 {
            let v = splice_buf[f * 2];
            assert!(v < prev, "expected monotonic splice decrease at frame {f}: {v} vs {prev}");
            assert!((v - splice_buf[f * 2 + 1]).abs() < 1e-6);
            prev = v;
        }
        assert!((splice_buf[4 * 2] + 0.75).abs() < 1e-6);
        assert!(splice_buf[10..].iter().all(|&s| s == -0.75));

        // Fade-out ramps from -0.75 -> 0.0 over 5 frames and silences the rest of the buffer
        dc.trigger_fade_out();
        let mut fo_buf = vec![-0.75_f32; 20];
        assert!(dc.process(&mut fo_buf));
        assert!(fo_buf[0].abs() < 0.75 && fo_buf[0].abs() > 0.0);
        assert!(fo_buf[4 * 2].abs() < 1e-6);
        assert!(fo_buf[10..].iter().all(|&s| s == 0.0));

        // Subsequent buffers stay silenced until reset + fade-in
        let mut silent_buf = vec![0.5_f32; 10];
        assert!(dc.process(&mut silent_buf));
        assert!(silent_buf.iter().all(|&s| s == 0.0));

        // Resume with fade-in ramps 0.0 -> +0.5 over 5 frames, then bit-exact +0.5
        dc.reset_from_fade_out();
        dc.trigger_fade_in();
        let mut fi_buf = vec![0.5_f32; 20];
        assert!(!dc.process(&mut fi_buf));
        assert!(fi_buf[0] > 0.0 && fi_buf[0] < 0.5);
        assert!((fi_buf[4 * 2] - 0.5).abs() < 1e-6);
        assert!(fi_buf[10..].iter().all(|&s| s == 0.5));
    }

    #[test]
    fn null_audio_provider_advances_in_real_time_and_stops_cleanly() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("rt.wav");
        write_pcm16_wav(&p, 44_100, 2, &vec![1000i16; 88_200]); // 1.0 s

        let mut engine = PlaybackEngine::new(Arc::new(NullAudioProvider));
        engine
            .load_queue(vec![make_track_record("rt", &p, 44_100, 1.0)], 0, true)
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_millis(500);
        let mut pos1 = 0.0;
        while std::time::Instant::now() < deadline {
            pos1 = engine.status().position_seconds;
            if pos1 > 0.02 {
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
        assert!(pos1 > 0.02, "expected real-time progress, got {pos1}");

        engine.pause().unwrap();
        assert_eq!(
            engine
                .session
                .as_ref()
                .unwrap()
                .shared
                .fade_out_state
                .load(Ordering::Acquire),
            FADE_OUT_DONE,
            "real-time pause should complete 5 ms de-click fade-out before pausing stream"
        );
        let paused_pos = engine.status().position_seconds;
        thread::sleep(Duration::from_millis(50));
        assert!((engine.status().position_seconds - paused_pos).abs() < 0.015);
        assert_eq!(engine.status().underruns, 0);
        engine.stop();
    }

    #[test]
    fn append_tracks_clear_queue_and_status_runtime_and_device_name() {
        let tmp = tempfile::tempdir().unwrap();
        let p1 = tmp.path().join("one.wav");
        let p2 = tmp.path().join("two.wav");
        write_pcm16_wav(&p1, 44_100, 2, &vec![4000i16; 8820]);
        write_pcm16_wav(&p2, 44_100, 2, &vec![-4000i16; 8820]);

        let cap = CaptureAudioProvider::new();
        let mut engine = PlaybackEngine::new(Arc::new(cap));
        let t1 = make_track_record("one", &p1, 44_100, 120.0);
        let t2 = make_track_record("two", &p2, 44_100, 185.0);

        // Appending onto empty queue loads track paused & ready
        engine.append_tracks(vec![t1]).unwrap();
        let st1 = engine.status();
        assert_eq!(st1.queue_count, 1);
        assert!((st1.queue_duration_seconds - 120.0).abs() < 1e-6);
        assert_eq!(st1.output_device_name.as_deref(), Some("Capture Test Device"));
        assert_eq!(st1.state, PlaybackState::Paused);

        // Start playing then append another track without stopping playback
        engine.play().unwrap();
        engine.append_tracks(vec![t2]).unwrap();
        let st2 = engine.status();
        assert_eq!(st2.state, PlaybackState::Playing);
        assert_eq!(st2.queue_count, 2);
        assert!((st2.queue_duration_seconds - 305.0).abs() < 1e-6);

        // Empty append is a safe no-op
        engine.append_tracks(Vec::new()).unwrap();
        assert_eq!(engine.status().queue_count, 2);

        // Clear queue stops playback and empties queue & duration
        engine.clear_queue();
        let st3 = engine.status();
        assert_eq!(st3.state, PlaybackState::Stopped);
        assert_eq!(st3.queue_count, 0);
        assert_eq!(st3.queue_duration_seconds, 0.0);
        assert!(st3.current_track.is_none());
    }

    #[test]
    fn live_replaygain_and_equalizer_apply_without_reopening_stream() {
        use crate::audio::equalizer::{find_builtin_preset, EqualizerSettings};
        use crate::audio::normalization::{NormalizationMode, NormalizationSettings};

        let tmp = tempfile::tempdir().unwrap();
        let p1 = tmp.path().join("rg.wav");
        // Constant +16384 (+0.5) at 48 kHz stereo for 0.5 s
        write_pcm16_wav(&p1, 48_000, 2, &vec![16384i16; 48_000]);

        let cap = CaptureAudioProvider::new();
        let mut engine = PlaybackEngine::new(Arc::new(cap.clone()));
        let mut track = make_track_record("rg", &p1, 48_000, 0.5);
        track.replaygain_track_gain = Some(-6.0206); // ~0.5x linear
        track.replaygain_track_peak = Some(0.9);

        engine.load_queue(vec![track], 0, true).unwrap();
        wait_for_buffer(&engine);

        // 1. Both ReplayGain & EQ off -> bit-exact +0.5
        let s_off = cap.pull_frames(128);
        assert!(s_off.iter().all(|&s| (s - 0.5).abs() < 1e-4));

        // 2. Turn ReplayGain ON live -> scales by -6 dB (~0.25) with zero device reopen!
        engine.set_normalization(NormalizationSettings {
            mode: NormalizationMode::Auto,
            ..Default::default()
        });
        let s_rg = cap.pull_frames(128);
        assert!(
            s_rg.iter().all(|&s| (s - 0.25).abs() < 1e-3),
            "expected ~0.25 after -6 dB ReplayGain, got {}",
            s_rg[0]
        );

        // 3. Turn ReplayGain OFF and enable Bass Boost EQ live -> headroom attenuates DC/flat tone smoothly
        engine.set_normalization(NormalizationSettings::default());
        engine.set_equalizer(EqualizerSettings {
            enabled: true,
            gains: find_builtin_preset("bass-boost").unwrap().gains,
            preamp_db: 0.0,
            preset: Some("bass-boost".into()),
        });
        // Pull past the 20 ms (960 frame) EQ crossfade
        let _ = cap.pull_frames(1200);
        let s_eq = cap.pull_frames(128);
        assert!(
            s_eq.iter().all(|&s| s > 0.1 && s < 0.35),
            "expected clip-safe headroom-attenuated EQ output, got {}",
            s_eq[0]
        );

        // Critical invariant: audio output device was NEVER reopened across live DSP toggles!
        assert_eq!(cap.opened_formats().len(), 1);
    }

    #[test]
    fn gapless_tracks_honor_replaygain_album_context_in_auto_and_per_track_in_track_mode() {
        use crate::audio::normalization::{NormalizationMode, NormalizationSettings};

        let tmp = tempfile::tempdir().unwrap();
        let p1 = tmp.path().join("alb1.wav");
        let p2 = tmp.path().join("alb2.wav");
        // 500 frames each at 44.1 kHz stereo, constant +16384 (+0.5)
        write_pcm16_wav(&p1, 44_100, 2, &vec![16384i16; 1000]);
        write_pcm16_wav(&p2, 44_100, 2, &vec![16384i16; 1000]);

        let mut t1 = make_track_record("alb1", &p1, 44_100, 500.0 / 44_100.0);
        t1.replaygain_track_gain = Some(-6.0206); // ~0.5x
        t1.replaygain_track_peak = Some(0.9);
        t1.replaygain_album_gain = Some(-3.0103); // ~0.7071x
        t1.replaygain_album_peak = Some(0.95);

        let mut t2 = make_track_record("alb2", &p2, 44_100, 500.0 / 44_100.0);
        t2.replaygain_track_gain = Some(-12.0412); // ~0.25x
        t2.replaygain_track_peak = Some(0.9);
        t2.replaygain_album_gain = Some(-3.0103); // ~0.7071x
        t2.replaygain_album_peak = Some(0.95);

        // 1. Auto mode (same album in order) -> BOTH gapless tracks use album gain (~0.5 * 0.7071 = 0.3536)
        let cap_auto = CaptureAudioProvider::new();
        let mut eng_auto = PlaybackEngine::new(Arc::new(cap_auto.clone()));
        eng_auto.set_normalization(NormalizationSettings {
            mode: NormalizationMode::Auto,
            ..Default::default()
        });
        eng_auto
            .load_queue(vec![t1.clone(), t2.clone()], 0, true)
            .unwrap();
        wait_for_eos_queued(&eng_auto);

        let mut auto_out = Vec::new();
        for _ in 0..10 {
            auto_out.extend(cap_auto.pull_frames(100));
        }
        assert_eq!(auto_out.len(), 2000);
        assert!(
            auto_out.iter().all(|&s| (s - 0.35355).abs() < 2e-3),
            "expected shared album gain ~0.3536 across both tracks, got first={} last={}",
            auto_out[0],
            auto_out[1999]
        );
        assert_eq!(cap_auto.opened_formats().len(), 1);

        // 2. Track mode -> Track 1 plays at -6 dB (~0.25), Track 2 switches at gapless boundary to -12 dB (~0.125)
        let cap_trk = CaptureAudioProvider::new();
        let mut eng_trk = PlaybackEngine::new(Arc::new(cap_trk.clone()));
        eng_trk.set_normalization(NormalizationSettings {
            mode: NormalizationMode::Track,
            ..Default::default()
        });
        eng_trk.load_queue(vec![t1, t2], 0, true).unwrap();
        wait_for_eos_queued(&eng_trk);

        let mut trk_out = Vec::new();
        for _ in 0..10 {
            trk_out.extend(cap_trk.pull_frames(100));
        }
        assert_eq!(trk_out.len(), 2000);
        assert!(
            trk_out[..1000].iter().all(|&s| (s - 0.25).abs() < 2e-3),
            "expected track 1 at -6 dB (~0.25), got {}",
            trk_out[0]
        );
        // After boundary callback updates norm_linear, subsequent pulls of Track 2 are at -12 dB (~0.125)
        assert!(
            trk_out[1200..2000].iter().all(|&s| (s - 0.125).abs() < 2e-3),
            "expected track 2 at -12 dB (~0.125), got {}",
            trk_out[1500]
        );
        assert_eq!(cap_trk.opened_formats().len(), 1);
    }

    #[test]
    fn live_retarget_declick_and_rapid_seek_under_active_eq_and_replaygain() {
        use crate::audio::equalizer::{find_builtin_preset, EqualizerSettings};
        use crate::audio::normalization::{NormalizationMode, NormalizationSettings};

        let tmp = tempfile::tempdir().unwrap();
        let p1 = tmp.path().join("track_a.wav");
        let p2 = tmp.path().join("track_b.wav");
        // 2 seconds at 1000 Hz stereo: track_a = +0.5, track_b = -0.5
        write_pcm16_wav(&p1, 1000, 2, &vec![16384i16; 4000]);
        write_pcm16_wav(&p2, 1000, 2, &vec![-16384i16; 4000]);

        let cap = CaptureAudioProvider::new();
        let mut engine = PlaybackEngine::new(Arc::new(cap.clone()));
        let mut t1 = make_track_record("ta", &p1, 1000, 2.0);
        t1.replaygain_track_gain = Some(-6.0206);
        t1.replaygain_track_peak = Some(0.9);
        let mut t2 = make_track_record("tb", &p2, 1000, 2.0);
        t2.replaygain_track_gain = Some(-6.0206);
        t2.replaygain_track_peak = Some(0.9);

        engine.set_normalization(NormalizationSettings {
            mode: NormalizationMode::Track,
            ..Default::default()
        });
        engine.load_queue(vec![t1, t2], 0, true).unwrap();
        wait_for_buffer(&engine);

        // Track A plays at +0.25 (after -6 dB ReplayGain)
        let first = cap.pull_frames(50);
        assert!(first.iter().all(|&s| (s - 0.25).abs() < 2e-3));

        // Live mid-song switch to Track B (-0.25): first 5 frames splice smoothly, rest exact -0.25
        let ramp_samples = declick_frames_for_rate(1000) * 2;
        engine.select_index(1, true).unwrap();
        let switched = cap.pull_frames(50);
        assert!(
            switched[0] < 0.25 && switched[0] > 0.0,
            "expected smooth retarget splice from +0.25, got {}",
            switched[0]
        );
        assert!(switched[ramp_samples..].iter().all(|&s| (s + 0.25).abs() < 2e-3));

        // Enable EQ and perform rapid back-to-back seeks -> zero underruns, zero NaNs, single open device
        engine.set_equalizer(EqualizerSettings {
            enabled: true,
            gains: find_builtin_preset("loudness").unwrap().gains,
            preamp_db: 0.0,
            preset: Some("loudness".into()),
        });
        for pos in [0.4, 1.5, 0.2, 1.1, 0.8] {
            engine.seek(pos).unwrap();
            let chunk = cap.pull_frames(40);
            assert_eq!(chunk.len(), 80);
            assert!(chunk.iter().all(|s| s.is_finite()));
        }
        assert_eq!(engine.status().underruns, 0);
        assert_eq!(cap.opened_formats().len(), 1);
    }

    #[test]
    fn queue_edit_insert_next_remove_and_move_preserve_active_playback() {
        let dir = tempfile::tempdir().unwrap();
        let make = |name: &str, sample: i16| {
            let p = dir.path().join(format!("{name}.wav"));
            write_pcm16_wav(&p, 1000, 2, &vec![sample; 2000]);
            make_track_record(name, &p, 1000, 1.0)
        };
        let t_a = make("A", 3000);
        let t_b = make("B", 6000);
        let t_c = make("C", 9000);
        let t_d = make("D", 12000);

        let cap = CaptureAudioProvider::new();
        let mut engine = PlaybackEngine::new(Arc::new(cap));
        engine.load_queue(vec![t_a.clone(), t_b.clone(), t_c.clone()], 1, true).unwrap();
        assert_eq!(engine.status().current_index, Some(1));
        assert_eq!(engine.status().current_track.unwrap().id, "B");

        // 1. Insert D as Play Next -> [A, B, D, C], active remains B at index 1
        engine.insert_tracks_next(vec![t_d.clone()]).unwrap();
        let ids: Vec<String> = engine
            .visible_queue()
            .into_iter()
            .map(|(t, _)| t.id)
            .collect();
        assert_eq!(ids, vec!["A", "B", "D", "C"]);
        assert_eq!(engine.status().current_index, Some(1));

        // 2. Removing active track fails cleanly
        assert!(engine.remove_queue_index(1).is_err());
        assert!(engine.remove_queue_index(99).is_err());

        // 3. Removing index 0 (before active) shifts active index from 1 -> 0 while keeping B playing
        let removed = engine.remove_queue_index(0).unwrap();
        assert_eq!(removed.id, "A");
        let ids: Vec<String> = engine
            .visible_queue()
            .into_iter()
            .map(|(t, _)| t.id)
            .collect();
        assert_eq!(ids, vec!["B", "D", "C"]);
        assert_eq!(engine.status().current_index, Some(0));
        assert_eq!(engine.status().current_track.unwrap().id, "B");

        // 4. Move C (index 2) to index 0 -> [C, B, D], active B remaps from 0 -> 1
        engine.move_queue_index(2, 0).unwrap();
        let ids: Vec<String> = engine
            .visible_queue()
            .into_iter()
            .map(|(t, _)| t.id)
            .collect();
        assert_eq!(ids, vec!["C", "B", "D"]);
        assert_eq!(engine.status().current_index, Some(1));
        assert_eq!(engine.status().current_track.unwrap().id, "B");

        // 5. Out-of-bounds move fails cleanly; no-op move succeeds
        assert!(engine.move_queue_index(0, 10).is_err());
        engine.move_queue_index(1, 1).unwrap();

        // 6. Next advances to D (index 2)
        engine.next().unwrap();
        assert_eq!(engine.status().current_index, Some(2));
        assert_eq!(engine.status().current_track.unwrap().id, "D");
    }

    #[test]
    fn disc_progress_advances_continuously_across_tracks_shuffle_and_radio() {
        let p = Path::new("dummy.wav");
        let tracks = vec![
            make_track_record("t1", p, 44100, 180.0),
            make_track_record("t2", p, 44100, 240.0),
            make_track_record("t3", p, 44100, 180.0),
        ];
        // Normal order: total = 600s
        let order = [0, 1, 2];
        let end_of_t1 = compute_disc_progress(&tracks, &order, 0, 180.0, 180.0, false);
        let start_of_t2 = compute_disc_progress(&tracks, &order, 1, 0.0, 240.0, false);
        assert!((end_of_t1 - 0.3).abs() < 1e-9);
        assert!((end_of_t1 - start_of_t2).abs() < 1e-9, "must not reset between track 1 and 2");

        let mid_t2 = compute_disc_progress(&tracks, &order, 1, 120.0, 240.0, false);
        assert!((mid_t2 - 0.5).abs() < 1e-9);

        let end_of_t2 = compute_disc_progress(&tracks, &order, 1, 240.0, 240.0, false);
        let start_of_t3 = compute_disc_progress(&tracks, &order, 2, 0.0, 180.0, false);
        assert!((end_of_t2 - 0.7).abs() < 1e-9);
        assert!((end_of_t2 - start_of_t3).abs() < 1e-9, "must not reset between track 2 and 3");

        let end_of_t3 = compute_disc_progress(&tracks, &order, 2, 180.0, 180.0, false);
        assert!((end_of_t3 - 1.0).abs() < 1e-9);

        // Shuffle order [2, 0, 1]: tracks advance smoothly in play_order without jumping back
        let shuffled = [2, 0, 1];
        let shuf_end_first = compute_disc_progress(&tracks, &shuffled, 2, 180.0, 180.0, false);
        let shuf_start_second = compute_disc_progress(&tracks, &shuffled, 0, 0.0, 180.0, false);
        assert!((shuf_end_first - 0.3).abs() < 1e-9);
        assert!((shuf_end_first - shuf_start_second).abs() < 1e-9);

        // Radio mode: appending a second track never drops progress backward
        let radio_t1_end = compute_disc_progress(&tracks[..1], &[0], 0, 180.0, 180.0, true);
        let radio_t2_start = compute_disc_progress(&tracks[..2], &[0, 1], 1, 0.0, 240.0, true);
        assert!((radio_t1_end - (180.0 / RADIO_VIRTUAL_DISC_SECS)).abs() < 1e-9);
        assert!((radio_t1_end - radio_t2_start).abs() < 1e-9);

        // Edge cases
        assert_eq!(compute_disc_progress(&[], &[], 0, 10.0, 100.0, false), 0.0);
        assert_eq!(compute_disc_progress(&tracks, &order, 99, 10.0, 100.0, false), 0.0);
        assert_eq!(compute_disc_progress(&tracks, &order, 0, f64::NAN, 180.0, false), 0.0);
    }

    #[test]
    fn system_default_follows_os_default_device_changes_preserving_position_and_state() {
        let tmp = tempfile::tempdir().unwrap();
        let p1 = tmp.path().join("long.wav");
        // 4 seconds at 1000 Hz stereo
        write_pcm16_wav(&p1, 1000, 2, &vec![8192i16; 8000]);

        let cap = CaptureAudioProvider::new();
        cap.set_default_device("dev-1", "Speakers");

        let mut engine = PlaybackEngine::new(Arc::new(cap.clone()));
        engine
            .load_queue(vec![make_track_record("t1", &p1, 1000, 4.0)], 0, true)
            .unwrap();
        wait_for_buffer(&engine);

        // Advance playback to ~1.0 s on initial default device
        let _ = cap.pull_frames(1000);
        let st1 = engine.status();
        assert_eq!(st1.state, PlaybackState::Playing);
        assert_eq!(st1.output_device_name.as_deref(), Some("Speakers"));
        assert!((st1.position_seconds - 1.0).abs() < 0.05);
        assert_eq!(cap.opened_devices().len(), 1);

        // 1. OS default changes while playing -> reopens on new device, stays Playing at ~1.0 s
        cap.set_default_device("dev-2", "Headphones");
        let st2 = engine.status();
        assert_eq!(st2.state, PlaybackState::Playing);
        assert_eq!(st2.output_device_name.as_deref(), Some("Headphones"));
        assert!(
            (st2.position_seconds - 1.0).abs() < 0.1,
            "expected preserved position ~1.0s, got {}",
            st2.position_seconds
        );
        assert_eq!(
            cap.opened_devices(),
            vec![
                (None, "Speakers".to_string()),
                (None, "Headphones".to_string()),
            ]
        );

        // 2. OS default changes while paused -> reopens paused on new device at preserved position
        engine.pause().unwrap();
        cap.set_default_device("dev-3", "USB DAC");
        let st3 = engine.status();
        assert_eq!(st3.state, PlaybackState::Paused);
        assert_eq!(st3.output_device_name.as_deref(), Some("USB DAC"));
        assert!((st3.position_seconds - 1.0).abs() < 0.1);
        assert_eq!(cap.opened_devices().len(), 3);

        // 3. Explicit device selected -> OS default change must NOT hijack playback
        engine.set_device_name(Some("Studio Monitor".into())).unwrap();
        engine.play().unwrap();
        assert_eq!(cap.opened_devices().len(), 4);
        cap.set_default_device("dev-4", "Bluetooth");
        let st4 = engine.status();
        assert_eq!(st4.state, PlaybackState::Playing);
        assert_eq!(st4.output_device_name.as_deref(), Some("Studio Monitor"));
        assert_eq!(cap.opened_devices().len(), 4);

        // 4. Switching back to System default syncs baseline without double-reopening on next poll
        engine.set_device_name(None).unwrap();
        assert_eq!(cap.opened_devices().len(), 5);
        let st5 = engine.status();
        assert_eq!(st5.output_device_name.as_deref(), Some("Bluetooth"));
        assert_eq!(cap.opened_devices().len(), 5);
    }

    #[test]
    fn system_default_recovers_from_invalidated_stream_and_temporary_device_loss() {
        let tmp = tempfile::tempdir().unwrap();
        let p1 = tmp.path().join("long.wav");
        write_pcm16_wav(&p1, 1000, 2, &vec![8192i16; 8000]);

        let cap = CaptureAudioProvider::new();
        cap.set_default_device("dev-1", "USB Headphones");

        let mut engine = PlaybackEngine::new(Arc::new(cap.clone()));
        engine
            .load_queue(vec![make_track_record("t1", &p1, 1000, 4.0)], 0, true)
            .unwrap();
        wait_for_buffer(&engine);
        let _ = cap.pull_frames(500);

        // Unplug the only device: stream invalidated + no default device available
        cap.invalidate_active_stream();
        cap.clear_default_device();
        let st_lost = engine.status();
        assert_eq!(st_lost.state, PlaybackState::Paused);
        assert!((st_lost.position_seconds - 0.5).abs() < 0.05);

        // New default device appears -> automatically recovers and resumes playback at ~0.5 s
        cap.set_default_device("dev-2", "Built-in Speakers");
        let st_rec = engine.status();
        assert_eq!(st_rec.state, PlaybackState::Playing);
        assert_eq!(st_rec.output_device_name.as_deref(), Some("Built-in Speakers"));
        assert!((st_rec.position_seconds - 0.5).abs() < 0.1);

        // Stream invalidation with same device still default (e.g. driver reset/format change) reopens cleanly
        let before_reopens = cap.opened_devices().len();
        cap.invalidate_active_stream();
        let st_reset = engine.status();
        assert_eq!(st_reset.state, PlaybackState::Playing);
        assert_eq!(cap.opened_devices().len(), before_reopens + 1);

        // If user pauses while waiting for a device, returning device restores paused instead of auto-playing
        cap.clear_default_device();
        let _ = engine.status();
        engine.pause().unwrap();
        cap.set_default_device("dev-3", "New DAC");
        let st_paused = engine.status();
        assert_eq!(st_paused.state, PlaybackState::Paused);
        assert_eq!(st_paused.output_device_name.as_deref(), Some("New DAC"));
    }
}
