use std::collections::{HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rand::seq::SliceRandom;
use serde::{Deserialize, Serialize};

use crate::audio::decoder::SymphoniaDecoder;
use crate::audio::dsp::{apply_volume_in_place, StreamResampler};
use crate::audio::output::{AudioOutputProvider, AudioOutputStream};
use crate::audio::{OutputNotice, PcmFormat};
use crate::db::TrackRecord;
use crate::playback::radio_picker::RadioPicker;
use crate::playback::seek::parse_seek;
use crate::playback::{PlaybackState, RepeatMode};
use crate::radio::RadioFilter;
use crate::{Error, Result};

const RING_SECONDS: usize = 2;
const PREV_RESTART_THRESHOLD_SECS: f64 = 3.0;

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
}

struct TrackBoundary {
    at_stream_frame: u64,
    queue_index: usize,
    duration_seconds: f64,
}

struct TimelineBookkeeping {
    boundaries: VecDeque<TrackBoundary>,
    pending_reopen: Option<usize>,
    skipped: Vec<SkippedTrack>,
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

/// Interleaved PCM ring buffer guarded by a short-lived lock (matching MusicSpin's `PlaybackBuffer`).
/// Audio callbacks use bounded `try_lock` (never blocking); seek/retarget flushes synchronously
/// in O(1) so fresh post-seek audio is ready before the very next hardware audio interrupt.
struct PcmRing {
    buf: Vec<f32>,
    read: usize,
    write: usize,
    len: usize,
}

impl PcmRing {
    fn new(capacity: usize) -> Self {
        Self {
            buf: vec![0.0; capacity.max(1)],
            read: 0,
            write: 0,
            len: 0,
        }
    }

    fn clear(&mut self) {
        self.read = 0;
        self.write = 0;
        self.len = 0;
    }

    fn vacant(&self) -> usize {
        self.buf.len() - self.len
    }

    fn push_slice(&mut self, src: &[f32]) -> usize {
        let count = src.len().min(self.vacant());
        if count == 0 {
            return 0;
        }
        let cap = self.buf.len();
        let first = count.min(cap - self.write);
        self.buf[self.write..self.write + first].copy_from_slice(&src[..first]);
        let rem = count - first;
        if rem > 0 {
            self.buf[..rem].copy_from_slice(&src[first..count]);
        }
        self.write = (self.write + count) % cap;
        self.len += count;
        count
    }

    fn pop_slice(&mut self, dst: &mut [f32]) -> usize {
        let count = dst.len().min(self.len);
        if count == 0 {
            return 0;
        }
        let cap = self.buf.len();
        let first = count.min(cap - self.read);
        dst[..first].copy_from_slice(&self.buf[self.read..self.read + first]);
        let rem = count - first;
        if rem > 0 {
            dst[first..count].copy_from_slice(&self.buf[..rem]);
        }
        self.read = (self.read + count) % cap;
        self.len -= count;
        count
    }
}

struct SessionShared {
    ring: Mutex<PcmRing>,
    volume_bits: Arc<AtomicU32>,
    frames_played: AtomicU64,
    track_start_frame: AtomicU64,
    track_seek_offset_secs_bits: AtomicU64,
    active_queue_index: AtomicUsize,
    active_duration_bits: AtomicU64,
    next_boundary_frame: AtomicU64,
    eos_frame: AtomicU64,
    eos_reached: AtomicBool,
    underruns: AtomicU64,
    /// Number of in-flight control commands (`Seek`/`Retarget`) waiting for the decode thread,
    /// used to immediately interrupt a full-ring push sleep even when playback is paused.
    cmd_pending: AtomicU64,
    /// True while decode thread has finished pushing fresh post-flush samples (or EOS).
    buffered_ready: AtomicBool,
    timeline: Mutex<TimelineBookkeeping>,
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

pub struct PlaybackEngine {
    provider: Arc<dyn AudioOutputProvider>,
    nav: Arc<Mutex<QueueNavigator>>,
    session: Option<ActiveSession>,
    state: PlaybackState,
    current_index: Option<usize>,
    volume_bits: Arc<AtomicU32>,
    exclusive: bool,
    gapless: bool,
    device_name: Option<String>,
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
            exclusive: false,
            gapless: true,
            device_name: None,
            last_notice: None,
            skipped: Vec::new(),
        }
    }

    pub fn set_gapless(&mut self, gapless: bool) {
        self.gapless = gapless;
    }

    pub fn set_device_name(&mut self, device: Option<String>) -> Result<()> {
        self.device_name = device;
        self.reopen_current_if_active()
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
                session.shared.active_queue_index.store(0, Ordering::Release);
            }
        }
    }

    pub fn visible_queue(&self) -> Vec<(TrackRecord, bool)> {
        let active = self.active_queue_index();
        self.nav.lock().unwrap().visible_queue(active)
    }

    pub fn play(&mut self) -> Result<()> {
        if let Some(session) = &mut self.session {
            if session.shared.eos_reached.load(Ordering::Acquire) {
                if let Some(idx) = self.current_index {
                    return self.start_or_retarget_index(idx, 0.0, true, false);
                }
            }
            session.stream.play()?;
            self.state = PlaybackState::Playing;
            return Ok(());
        }

        let start = self.current_index.unwrap_or(0);
        let has_tracks = !self.nav.lock().unwrap().queue.is_empty();
        if has_tracks {
            self.start_or_retarget_index(start, 0.0, true, true)?;
        }
        Ok(())
    }

    pub fn pause(&mut self) -> Result<()> {
        if let Some(session) = &mut self.session {
            session.stream.pause()?;
            if self.state == PlaybackState::Playing {
                self.state = PlaybackState::Paused;
            }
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
        if let Some(mut session) = self.session.take() {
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
            let active_idx = session.shared.active_queue_index.load(Ordering::Acquire);
            let same_track = {
                let nav = self.nav.lock().unwrap();
                nav.play_order.get(nav.decode_order_pos).copied() == Some(active_idx)
            };

            if same_track && !session.shared.eos_reached.load(Ordering::Acquire) {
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
        let action = if let Some(session) = &self.session {
            self.current_index = Some(session.shared.active_queue_index.load(Ordering::Acquire));
            if session.shared.eos_reached.load(Ordering::Acquire) {
                let pending = session.shared.timeline.lock().unwrap().pending_reopen;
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
                let s_skipped = session.shared.timeline.lock().unwrap().skipped.clone();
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
            Some(session.shared.active_queue_index.load(Ordering::Acquire))
        } else {
            self.current_index
        }
    }

    fn current_position_seconds(&self) -> f64 {
        let Some(session) = &self.session else {
            return 0.0;
        };
        let offset = f64::from_bits(
            session
                .shared
                .track_seek_offset_secs_bits
                .load(Ordering::Acquire),
        );
        let dur = self.current_duration_seconds();
        let sr = session.stream.format().sample_rate.max(1) as f64;
        let played = session.shared.frames_played.load(Ordering::Acquire);
        let start = session.shared.track_start_frame.load(Ordering::Acquire);
        let elapsed = offset + played.saturating_sub(start) as f64 / sr;
        if dur > 0.0 {
            elapsed.min(dur)
        } else {
            elapsed
        }
    }

    fn current_duration_seconds(&self) -> f64 {
        if let Some(session) = &self.session {
            f64::from_bits(session.shared.active_duration_bits.load(Ordering::Acquire))
        } else {
            let nav = self.nav.lock().unwrap();
            self.current_index
                .and_then(|i| nav.queue.get(i))
                .map(|t| t.duration_seconds)
                .unwrap_or(0.0)
        }
    }

    fn collect_skipped(&mut self, session: &ActiveSession) {
        let more = session.shared.timeline.lock().unwrap().skipped.clone();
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

        let initial_duration = decoder.duration_seconds();
        let ring_cap = (new_format.sample_rate.max(48_000) as usize)
            * (new_format.channels as usize)
            * RING_SECONDS;

        let shared = Arc::new(SessionShared {
            ring: Mutex::new(PcmRing::new(ring_cap.max(8192))),
            volume_bits: Arc::clone(&self.volume_bits),
            frames_played: AtomicU64::new(0),
            track_start_frame: AtomicU64::new(0),
            track_seek_offset_secs_bits: AtomicU64::new(actual_seek_secs.to_bits()),
            active_queue_index: AtomicUsize::new(chosen_idx),
            active_duration_bits: AtomicU64::new(initial_duration.to_bits()),
            next_boundary_frame: AtomicU64::new(u64::MAX),
            eos_frame: AtomicU64::new(u64::MAX),
            eos_reached: AtomicBool::new(false),
            underruns: AtomicU64::new(0),
            cmd_pending: AtomicU64::new(0),
            buffered_ready: AtomicBool::new(false),
            timeline: Mutex::new(TimelineBookkeeping {
                boundaries: VecDeque::new(),
                pending_reopen: None,
                skipped: Vec::new(),
            }),
        });

        let cb_shared = Arc::clone(&shared);
        let stream_channels_arc = Arc::new(AtomicUsize::new(new_format.channels as usize));
        let cb_channels = Arc::clone(&stream_channels_arc);

        let callback = Box::new(move |out: &mut [f32]| {
            let channels = cb_channels.load(Ordering::Relaxed).max(1);

            // Bounded non-blocking try-lock on the PCM ring (never blocks the audio thread)
            let read = {
                let mut locked = None;
                for _ in 0..64 {
                    if let Ok(g) = cb_shared.ring.try_lock() {
                        locked = Some(g);
                        break;
                    }
                    std::hint::spin_loop();
                }
                if let Some(mut ring) = locked {
                    ring.pop_slice(out)
                } else {
                    0
                }
            };
            if read < out.len() {
                out[read..].fill(0.0);
                if !cb_shared.eos_reached.load(Ordering::Acquire) {
                    let eos = cb_shared.eos_frame.load(Ordering::Acquire);
                    let cur = cb_shared.frames_played.load(Ordering::Acquire);
                    if cur + (read / channels) as u64 >= eos {
                        cb_shared.eos_reached.store(true, Ordering::Release);
                    } else if cb_shared.buffered_ready.load(Ordering::Acquire) {
                        cb_shared.underruns.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }

            let vol = f32::from_bits(cb_shared.volume_bits.load(Ordering::Relaxed));
            apply_volume_in_place(&mut out[..read], vol);

            let frames_read = (read / channels) as u64;
            let new_played = cb_shared
                .frames_played
                .fetch_add(frames_read, Ordering::AcqRel)
                + frames_read;

            let mut next_b = cb_shared.next_boundary_frame.load(Ordering::Acquire);
            if new_played >= next_b {
                if let Ok(mut tl) = cb_shared.timeline.try_lock() {
                    while let Some(front) = tl.boundaries.front() {
                        if new_played >= front.at_stream_frame {
                            let b = tl.boundaries.pop_front().unwrap();
                            cb_shared
                                .active_queue_index
                                .store(b.queue_index, Ordering::Release);
                            cb_shared
                                .track_start_frame
                                .store(b.at_stream_frame, Ordering::Release);
                            cb_shared
                                .track_seek_offset_secs_bits
                                .store(0.0_f64.to_bits(), Ordering::Release);
                            cb_shared
                                .active_duration_bits
                                .store(b.duration_seconds.to_bits(), Ordering::Release);
                        } else {
                            break;
                        }
                    }
                    next_b = tl
                        .boundaries
                        .front()
                        .map(|b| b.at_stream_frame)
                        .unwrap_or(u64::MAX);
                    cb_shared
                        .next_boundary_frame
                        .store(next_b, Ordering::Release);
                }
            }

            let eos = cb_shared.eos_frame.load(Ordering::Acquire);
            if new_played >= eos {
                cb_shared.eos_reached.store(true, Ordering::Release);
            }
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
            if shared.buffered_ready.load(Ordering::Acquire) {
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
                            clear_ring_and_reset_timeline(&shared, actual_secs);
                            total_pushed_frames = 0;
                            finished_stream = false;

                            // Decode & push the first fresh post-seek chunk immediately before
                            // replying so the very next audio interrupt plays the new position
                            // with zero silent buffer gap.
                            prefill_after_reset(
                                &mut decoder,
                                source_format,
                                out_channels,
                                &mut resampler,
                                &mut raw_buf,
                                &mut out_buf,
                                &shared,
                                &mut total_pushed_frames,
                            );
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
                    shared.active_queue_index.store(queue_index, Ordering::Release);
                    shared
                        .active_duration_bits
                        .store(decoder.duration_seconds().to_bits(), Ordering::Release);
                    clear_ring_and_reset_timeline(&shared, seek_offset_secs);
                    total_pushed_frames = 0;
                    finished_stream = false;

                    prefill_after_reset(
                        &mut decoder,
                        source_format,
                        out_channels,
                        &mut resampler,
                        &mut raw_buf,
                        &mut out_buf,
                        &shared,
                        &mut total_pushed_frames,
                    );
                    let _ = reply.send(());
                    continue;
                }
            }
        }

        if finished_stream {
            continue;
        }

        raw_buf.clear();
        match decoder.read_packet(&mut raw_buf) {
            Ok(0) => {
                if let Some(r) = &mut resampler {
                    out_buf.clear();
                    if r.flush(&mut out_buf).is_ok() && !out_buf.is_empty() {
                        if !push_all_interruptible(&out_buf, &stop, &shared) {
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
                            shared.timeline.lock().unwrap().skipped.push(SkippedTrack {
                                path: next_track.path,
                                reason: e.to_string(),
                            });
                        }
                    }
                }

                let Some((next_idx, next_dec)) = opened_next else {
                    shared
                        .eos_frame
                        .store(total_pushed_frames, Ordering::Release);
                    shared.buffered_ready.store(true, Ordering::Release);
                    finished_stream = true;
                    continue;
                };

                let next_fmt = next_dec.format();
                let can_gapless = gapless
                    && next_fmt.channels == stream_format.channels
                    && (!is_exclusive || next_fmt.matches_gapless(&source_format));

                if can_gapless {
                    let next_dur = next_dec.duration_seconds();
                    {
                        let mut tl = shared.timeline.lock().unwrap();
                        tl.boundaries.push_back(TrackBoundary {
                            at_stream_frame: total_pushed_frames,
                            queue_index: next_idx,
                            duration_seconds: next_dur,
                        });
                        if let Some(front) = tl.boundaries.front() {
                            shared
                                .next_boundary_frame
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
                    shared.timeline.lock().unwrap().pending_reopen = Some(next_idx);
                    shared
                        .eos_frame
                        .store(total_pushed_frames, Ordering::Release);
                    shared.buffered_ready.store(true, Ordering::Release);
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
                    if !push_all_interruptible(&out_buf, &stop, &shared) {
                        continue;
                    }
                    total_pushed_frames += (out_buf.len() / out_channels) as u64;
                    shared.buffered_ready.store(true, Ordering::Release);
                }
            }
            Err(_) => {
                shared
                    .eos_frame
                    .store(total_pushed_frames, Ordering::Release);
                shared.buffered_ready.store(true, Ordering::Release);
                finished_stream = true;
            }
        }
    }
}

/// Atomically clears stale pre-seek PCM samples from the ring buffer and resets timeline
/// counters so the very next audio callback starts cleanly at `seek_offset_secs`.
fn clear_ring_and_reset_timeline(shared: &SessionShared, seek_offset_secs: f64) {
    {
        let mut ring = shared.ring.lock().unwrap();
        ring.clear();
        shared.frames_played.store(0, Ordering::Release);
        shared.track_start_frame.store(0, Ordering::Release);
        shared
            .track_seek_offset_secs_bits
            .store(seek_offset_secs.to_bits(), Ordering::Release);
    }
    {
        let mut tl = shared.timeline.lock().unwrap();
        tl.boundaries.clear();
        tl.pending_reopen = None;
    }
    shared.next_boundary_frame.store(u64::MAX, Ordering::Release);
    shared.eos_frame.store(u64::MAX, Ordering::Release);
    shared.eos_reached.store(false, Ordering::Release);
    shared.buffered_ready.store(false, Ordering::Release);
}

#[allow(clippy::too_many_arguments)]
fn prefill_after_reset(
    decoder: &mut SymphoniaDecoder,
    source_format: PcmFormat,
    out_channels: usize,
    resampler: &mut Option<StreamResampler>,
    raw_buf: &mut Vec<f32>,
    out_buf: &mut Vec<f32>,
    shared: &SessionShared,
    total_pushed_frames: &mut u64,
) {
    // Decode just enough packets (typically 1-2, <0.5 ms from RAM) to seed the empty ring buffer.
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
                    let pushed = shared.ring.lock().unwrap().push_slice(out_buf);
                    *total_pushed_frames += (pushed / out_channels) as u64;
                    shared.buffered_ready.store(true, Ordering::Release);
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

/// Pushes samples to the ring buffer, yielding immediately if `stop` is raised or a new
/// control command (`Seek`/`Retarget`) arrives — preventing stalls when paused with a full buffer.
fn push_all_interruptible(
    mut slice: &[f32],
    stop: &AtomicBool,
    shared: &SessionShared,
) -> bool {
    while !slice.is_empty() {
        if stop.load(Ordering::Acquire) || shared.cmd_pending.load(Ordering::Acquire) > 0 {
            return false;
        }
        let pushed = shared.ring.lock().unwrap().push_slice(slice);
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
                if s.shared.buffered_ready.load(Ordering::Acquire) {
                    return;
                }
            }
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn wait_for_eos_queued(engine: &PlaybackEngine) {
        for _ in 0..80 {
            if let Some(s) = &engine.session {
                if s.shared.eos_frame.load(Ordering::Acquire) != u64::MAX {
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

        // Jump forward into negative half (2.5s) — very first pull must immediately render -0.5
        // with ZERO silent flush callback gap!
        engine.seek(2.5).unwrap();
        let after_fwd = cap.pull_frames(100);
        assert!(after_fwd.iter().all(|&s| (s + 0.5).abs() < 1e-3));

        // Jump backward into positive half (0.5s) — very first pull must immediately render +0.5
        engine.seek(0.5).unwrap();
        let after_back = cap.pull_frames(100);
        assert!(after_back.iter().all(|&s| (s - 0.5).abs() < 1e-3));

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
        assert!(after_seek.iter().all(|&s| (s + 0.25).abs() < 1e-3));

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
        let mut ring = PcmRing::new(6);
        assert_eq!(ring.push_slice(&[1.0, 2.0, 3.0, 4.0]), 4);
        let mut out = [0.0; 3];
        assert_eq!(ring.pop_slice(&mut out), 3);
        assert_eq!(out, [1.0, 2.0, 3.0]);

        // Wrap around the end of the internal Vec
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
    fn null_audio_provider_advances_in_real_time_and_stops_cleanly() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("rt.wav");
        write_pcm16_wav(&p, 44_100, 2, &vec![1000i16; 88_200]); // 1.0 s

        let mut engine = PlaybackEngine::new(Arc::new(NullAudioProvider));
        engine
            .load_queue(vec![make_track_record("rt", &p, 44_100, 1.0)], 0, true)
            .unwrap();
        thread::sleep(Duration::from_millis(80));
        let pos1 = engine.status().position_seconds;
        assert!(pos1 > 0.02, "expected real-time progress, got {pos1}");

        engine.pause().unwrap();
        let paused_pos = engine.status().position_seconds;
        thread::sleep(Duration::from_millis(50));
        assert!((engine.status().position_seconds - paused_pos).abs() < 0.015);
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
}
