use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, Stream, StreamConfig};

use crate::audio::dsp::TpdfDither;
use crate::audio::{AudioDeviceInfo, OutputNotice, PcmFormat};
use crate::{Error, Result};

pub type AudioRenderCallback = Box<dyn FnMut(&mut [f32]) + Send + 'static>;

/// Non-blocking snapshot of the current OS default output device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DefaultDeviceProbe {
    /// Provider does not monitor dynamic default-device changes, or initial probe is not ready yet.
    Unavailable,
    /// Monitoring is active and no default output device is currently available.
    NoDevice,
    /// Monitoring is active and this device is the current OS default output device.
    Device(AudioDeviceInfo),
}

pub trait AudioOutputStream: Send {
    fn format(&self) -> PcmFormat;
    fn is_exclusive(&self) -> bool;
    fn device_name(&self) -> Option<&str> {
        None
    }
    fn notice(&self) -> Option<OutputNotice>;
    /// Whether the underlying audio backend reported a stream error or device loss
    /// (for example, the active output device was unplugged or invalidated by the OS).
    fn is_invalidated(&self) -> bool {
        false
    }
    /// Whether this stream drives its audio callback asynchronously in real time,
    /// allowing `pause()`/`stop()` to wait briefly for a 5 ms de-click fade-out.
    fn supports_fade_wait(&self) -> bool {
        true
    }
    fn play(&mut self) -> Result<()>;
    fn pause(&mut self) -> Result<()>;
    fn close(&mut self);
}

pub trait AudioOutputProvider: Send + Sync {
    fn list_devices(&self) -> Result<Vec<AudioDeviceInfo>>;
    /// Returns a non-blocking snapshot of the current OS default output device, when supported.
    fn default_device_probe(&self) -> DefaultDeviceProbe {
        DefaultDeviceProbe::Unavailable
    }
    fn open_stream(
        &self,
        requested: PcmFormat,
        device_name: Option<&str>,
        exclusive: bool,
        callback: AudioRenderCallback,
    ) -> Result<Box<dyn AudioOutputStream>>;
}

/// Real cross-platform audio provider:
/// - Shared mode via `cpal` (WASAPI / CoreAudio / ALSA / PipeWire)
/// - Windows bit-perfect Exclusive mode via `wasapi` with automatic fallback to shared + notice
pub struct SystemAudioProvider;

struct SystemDefaultDeviceMonitor {
    latest: Arc<Mutex<DefaultDeviceProbe>>,
}

impl SystemDefaultDeviceMonitor {
    fn global() -> &'static Self {
        static INSTANCE: std::sync::OnceLock<SystemDefaultDeviceMonitor> =
            std::sync::OnceLock::new();
        INSTANCE.get_or_init(|| {
            let latest = Arc::new(Mutex::new(DefaultDeviceProbe::Unavailable));
            let slot = Arc::clone(&latest);
            let _ = thread::Builder::new()
                .name("musicspin-audio-mon".into())
                .spawn(move || {
                    #[cfg(target_os = "windows")]
                    let _ = wasapi::initialize_mta();

                    loop {
                        let next = match query_system_default_device() {
                            Some(dev) => DefaultDeviceProbe::Device(dev),
                            None => DefaultDeviceProbe::NoDevice,
                        };
                        if let Ok(mut guard) = slot.lock() {
                            if *guard != next {
                                *guard = next;
                            }
                        }
                        thread::sleep(Duration::from_millis(300));
                    }
                });
            Self { latest }
        })
    }

    fn probe(&self) -> DefaultDeviceProbe {
        self.latest
            .lock()
            .map(|g| g.clone())
            .unwrap_or(DefaultDeviceProbe::Unavailable)
    }
}

#[cfg(target_os = "windows")]
fn query_system_default_device() -> Option<AudioDeviceInfo> {
    if let Ok(dev) = wasapi::get_default_device(&wasapi::Direction::Render) {
        let id = dev.get_id().ok();
        let name = dev.get_friendlyname().ok();
        if let Some(id_or_name) = id.clone().or_else(|| name.clone()) {
            let display_name = name.unwrap_or_else(|| id_or_name.clone());
            return Some(AudioDeviceInfo {
                id: id_or_name,
                name: display_name,
                is_default: true,
            });
        }
    }
    None
}

#[cfg(not(target_os = "windows"))]
fn query_system_default_device() -> Option<AudioDeviceInfo> {
    let host = cpal::default_host();
    let dev = host.default_output_device()?;
    let name = dev.name().ok()?;
    Some(AudioDeviceInfo {
        id: name.clone(),
        name,
        is_default: true,
    })
}

impl AudioOutputProvider for SystemAudioProvider {
    fn list_devices(&self) -> Result<Vec<AudioDeviceInfo>> {
        let host = cpal::default_host();
        let default_name = host.default_output_device().and_then(|d| d.name().ok());
        let devices = host
            .output_devices()
            .map_err(|e| Error::Audio(format!("cannot enumerate output devices: {e}")))?;

        let mut list = Vec::new();
        for dev in devices {
            if let Ok(name) = dev.name() {
                let is_default = default_name.as_deref() == Some(name.as_str());
                list.push(AudioDeviceInfo {
                    id: name.clone(),
                    name,
                    is_default,
                });
            }
        }
        Ok(list)
    }

    fn default_device_probe(&self) -> DefaultDeviceProbe {
        SystemDefaultDeviceMonitor::global().probe()
    }

    fn open_stream(
        &self,
        requested: PcmFormat,
        device_name: Option<&str>,
        exclusive: bool,
        callback: AudioRenderCallback,
    ) -> Result<Box<dyn AudioOutputStream>> {
        #[cfg(target_os = "windows")]
        if exclusive {
            let slot = Arc::new(Mutex::new(Some(callback)));
            match WasapiExclusiveStream::open(requested, device_name, Arc::clone(&slot)) {
                Ok(stream) => return Ok(Box::new(stream)),
                Err(err) => {
                    let fallback_cb = slot
                        .lock()
                        .ok()
                        .and_then(|mut g| g.take())
                        .ok_or_else(|| Error::Audio("audio callback already consumed".into()))?;
                    let mut shared = CpalStream::open(
                        requested,
                        device_name,
                        fallback_cb,
                        Some(OutputNotice::ExclusiveFellBackToShared {
                            reason: err.to_string(),
                        }),
                    )?;
                    shared.exclusive_requested_failed = true;
                    return Ok(Box::new(shared));
                }
            }
        }

        #[cfg(not(target_os = "windows"))]
        let notice = if exclusive {
            Some(OutputNotice::ExclusiveFellBackToShared {
                reason: "exclusive mode uses shared cpal stream on this platform".into(),
            })
        } else {
            None
        };
        #[cfg(target_os = "windows")]
        let notice = None;

        let stream = CpalStream::open(requested, device_name, callback, notice)?;
        Ok(Box::new(stream))
    }
}

use std::sync::mpsc;

enum CpalCmd {
    Play(mpsc::SyncSender<Result<()>>),
    Pause(mpsc::SyncSender<Result<()>>),
    Close,
}

struct CpalStream {
    tx: Option<mpsc::Sender<CpalCmd>>,
    thread: Option<JoinHandle<()>>,
    format: PcmFormat,
    device_name: Option<String>,
    notice: Option<OutputNotice>,
    invalidated: Arc<AtomicBool>,
    #[cfg(target_os = "windows")]
    exclusive_requested_failed: bool,
}

impl CpalStream {
    fn open(
        _requested: PcmFormat,
        device_name: Option<&str>,
        callback: AudioRenderCallback,
        notice: Option<OutputNotice>,
    ) -> Result<Self> {
        let (ready_tx, ready_rx) =
            mpsc::sync_channel::<Result<(PcmFormat, Option<String>, Option<OutputNotice>)>>(1);
        let (cmd_tx, cmd_rx) = mpsc::channel::<CpalCmd>();
        let dev_name = device_name.map(|s| s.to_string());
        let invalidated = Arc::new(AtomicBool::new(false));
        let cb_invalidated = Arc::clone(&invalidated);

        let handle = thread::Builder::new()
            .name("musicspin-cpal".into())
            .spawn(move || {
                let opened =
                    build_cpal_stream(dev_name.as_deref(), callback, notice, cb_invalidated);
                let stream = match opened {
                    Ok((stream, fmt, resolved_name, resolved_notice)) => {
                        let _ = ready_tx.send(Ok((fmt, resolved_name, resolved_notice)));
                        stream
                    }
                    Err(err) => {
                        let _ = ready_tx.send(Err(err));
                        return;
                    }
                };

                while let Ok(cmd) = cmd_rx.recv() {
                    match cmd {
                        CpalCmd::Play(reply) => {
                            let res = stream
                                .play()
                                .map_err(|e| Error::Audio(format!("cpal play error: {e}")));
                            let _ = reply.send(res);
                        }
                        CpalCmd::Pause(reply) => {
                            let res = stream
                                .pause()
                                .map_err(|e| Error::Audio(format!("cpal pause error: {e}")));
                            let _ = reply.send(res);
                        }
                        CpalCmd::Close => break,
                    }
                }
                drop(stream);
            })
            .map_err(|e| Error::Audio(format!("cannot spawn cpal thread: {e}")))?;

        let (format, resolved_name, resolved_notice) = ready_rx
            .recv()
            .map_err(|_| Error::Audio("cpal thread terminated during init".into()))??;

        Ok(Self {
            tx: Some(cmd_tx),
            thread: Some(handle),
            format,
            device_name: resolved_name,
            notice: resolved_notice,
            invalidated,
            #[cfg(target_os = "windows")]
            exclusive_requested_failed: false,
        })
    }
}

fn build_cpal_stream(
    device_name: Option<&str>,
    mut callback: AudioRenderCallback,
    mut notice: Option<OutputNotice>,
    invalidated: Arc<AtomicBool>,
) -> Result<(Stream, PcmFormat, Option<String>, Option<OutputNotice>)> {
    let host = cpal::default_host();
    let device = if let Some(target) = device_name.filter(|s| !s.trim().is_empty()) {
        let found = host
            .output_devices()
            .ok()
            .and_then(|mut ds| ds.find(|d| d.name().ok().as_deref() == Some(target)));
        if let Some(dev) = found {
            dev
        } else {
            if notice.is_none() {
                notice = Some(OutputNotice::DeviceFallbackToDefault {
                    missing_device: target.to_string(),
                });
            }
            host.default_output_device()
                .ok_or_else(|| Error::Audio("no default output audio device".into()))?
        }
    } else {
        host.default_output_device()
            .ok_or_else(|| Error::Audio("no default output audio device".into()))?
    };

    let resolved_name = device.name().ok();
    let default_cfg = device
        .default_output_config()
        .map_err(|e| Error::Audio(format!("cannot read device output config: {e}")))?;

    let sample_format = default_cfg.sample_format();
    let config: StreamConfig = default_cfg.into();
    let pcm_format = PcmFormat::new(
        config.sample_rate.0,
        config.channels,
        match sample_format {
            SampleFormat::I16 | SampleFormat::U16 => 16,
            _ => 32,
        },
    );

    let err_fn = move |_err| {
        invalidated.store(true, Ordering::Release);
    };

    let stream = match sample_format {
        SampleFormat::F32 => device
            .build_output_stream(
                &config,
                move |data: &mut [f32], _| {
                    callback(data);
                },
                err_fn,
                None,
            )
            .map_err(|e| Error::Audio(format!("cpal f32 stream error: {e}")))?,
        SampleFormat::I16 => {
            let mut scratch = Vec::<f32>::new();
            let mut dither = TpdfDither::default();
            device
                .build_output_stream(
                    &config,
                    move |data: &mut [i16], _| {
                        if scratch.len() != data.len() {
                            scratch.resize(data.len(), 0.0);
                        }
                        callback(&mut scratch);
                        for (dst, &src) in data.iter_mut().zip(scratch.iter()) {
                            *dst = dither.f32_to_i16(src, true);
                        }
                    },
                    err_fn,
                    None,
                )
                .map_err(|e| Error::Audio(format!("cpal i16 stream error: {e}")))?
        }
        SampleFormat::U16 => {
            let mut scratch = Vec::<f32>::new();
            let mut dither = TpdfDither::default();
            device
                .build_output_stream(
                    &config,
                    move |data: &mut [u16], _| {
                        if scratch.len() != data.len() {
                            scratch.resize(data.len(), 0.0);
                        }
                        callback(&mut scratch);
                        for (dst, &src) in data.iter_mut().zip(scratch.iter()) {
                            let s = dither.f32_to_i16(src, true);
                            *dst = (s as i32 + 32768) as u16;
                        }
                    },
                    err_fn,
                    None,
                )
                .map_err(|e| Error::Audio(format!("cpal u16 stream error: {e}")))?
        }
        other => {
            return Err(Error::Audio(format!(
                "unsupported device sample format: {other:?}"
            )));
        }
    };

    Ok((stream, pcm_format, resolved_name, notice))
}

impl AudioOutputStream for CpalStream {
    fn format(&self) -> PcmFormat {
        self.format
    }

    fn is_exclusive(&self) -> bool {
        false
    }

    fn device_name(&self) -> Option<&str> {
        self.device_name.as_deref()
    }

    fn notice(&self) -> Option<OutputNotice> {
        self.notice.clone()
    }

    fn is_invalidated(&self) -> bool {
        self.invalidated.load(Ordering::Acquire)
    }

    fn play(&mut self) -> Result<()> {
        if let Some(tx) = &self.tx {
            let (rtx, rrx) = mpsc::sync_channel(1);
            let _ = tx.send(CpalCmd::Play(rtx));
            return rrx
                .recv()
                .map_err(|_| Error::Audio("cpal thread closed".into()))?;
        }
        Ok(())
    }

    fn pause(&mut self) -> Result<()> {
        if let Some(tx) = &self.tx {
            let (rtx, rrx) = mpsc::sync_channel(1);
            let _ = tx.send(CpalCmd::Pause(rtx));
            return rrx
                .recv()
                .map_err(|_| Error::Audio("cpal thread closed".into()))?;
        }
        Ok(())
    }

    fn close(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(CpalCmd::Close);
        }
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for CpalStream {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(target_os = "windows")]
mod wasapi_exclusive {
    use std::ffi::c_void;
    use std::sync::mpsc;

    use wasapi::{AudioClient, AudioRenderClient, DeviceCollection, Direction, Handle, SampleType, ShareMode, WaveFormat};

    use super::*;
    use crate::audio::dsp::{aligned_period_hns, encode_wire_samples, WireSampleFormat};

    const AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED_STR: &str = "0x88890019";

    #[link(name = "avrt")]
    unsafe extern "system" {
        fn AvSetMmThreadCharacteristicsW(task_name: *const u16, task_index: *mut u32) -> *mut c_void;
        fn AvRevertMmThreadCharacteristics(avrt_handle: *mut c_void) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentThread() -> *mut c_void;
        fn SetThreadPriority(thread: *mut c_void, priority: i32) -> i32;
    }

    struct MmcssGuard {
        handle: *mut c_void,
    }

    impl MmcssGuard {
        fn enter_pro_audio() -> Self {
            // "Pro Audio\0" in UTF-16
            let task: [u16; 10] = [
                b'P' as u16, b'r' as u16, b'o' as u16, b' ' as u16, b'A' as u16,
                b'u' as u16, b'd' as u16, b'i' as u16, b'o' as u16, 0,
            ];
            let mut task_index: u32 = 0;
            // SAFETY: valid null-terminated UTF-16 string and valid out pointer.
            let handle = unsafe {
                let _ = SetThreadPriority(GetCurrentThread(), 2 /* THREAD_PRIORITY_HIGHEST */);
                AvSetMmThreadCharacteristicsW(task.as_ptr(), &mut task_index)
            };
            Self { handle }
        }
    }

    impl Drop for MmcssGuard {
        fn drop(&mut self) {
            if !self.handle.is_null() {
                // SAFETY: handle returned by AvSetMmThreadCharacteristicsW.
                unsafe {
                    let _ = AvRevertMmThreadCharacteristics(self.handle);
                }
            }
        }
    }

    enum Cmd {
        Play,
        Pause,
        Close,
    }

    struct ActiveClient {
        client: AudioClient,
        render: AudioRenderClient,
        event: Handle,
        buffer_frames: usize,
        started: bool,
    }

    pub struct WasapiExclusiveStream {
        format: PcmFormat,
        device_name: Option<String>,
        notice: Option<OutputNotice>,
        invalidated: Arc<AtomicBool>,
        tx: Option<mpsc::Sender<Cmd>>,
        thread: Option<JoinHandle<()>>,
    }

    impl WasapiExclusiveStream {
        pub fn open(
            requested: PcmFormat,
            device_name: Option<&str>,
            callback_slot: Arc<Mutex<Option<AudioRenderCallback>>>,
        ) -> Result<Self> {
            let (ready_tx, ready_rx) =
                mpsc::sync_channel::<Result<(PcmFormat, Option<String>, Option<OutputNotice>)>>(1);
            let (cmd_tx, cmd_rx) = mpsc::channel::<Cmd>();
            let dev_name = device_name.map(|s| s.to_string());
            let invalidated = Arc::new(AtomicBool::new(false));
            let loop_invalidated = Arc::clone(&invalidated);

            let handle = thread::Builder::new()
                .name("musicspin-wasapi-excl".into())
                .spawn(move || {
                    let _ = wasapi::initialize_mta();
                    let _mmcss = MmcssGuard::enter_pro_audio();

                    let opened = open_and_init_exclusive(requested, dev_name.as_deref());
                    let (resolved_name, wire, wave_fmt, opened_pcm, notice, initial_client) =
                        match opened {
                            Ok(v) => v,
                            Err(e) => {
                                let _ = ready_tx.send(Err(e));
                                return;
                            }
                        };

                    let Some(callback) = callback_slot.lock().ok().and_then(|mut g| g.take()) else {
                        let _ = ready_tx.send(Err(Error::Audio("missing audio callback".into())));
                        return;
                    };

                    let _ = ready_tx.send(Ok((opened_pcm, resolved_name.clone(), notice)));

                    run_wasapi_loop(
                        resolved_name,
                        wire,
                        wave_fmt,
                        opened_pcm,
                        requested.bits_per_sample > 16,
                        initial_client,
                        callback,
                        cmd_rx,
                        loop_invalidated,
                    );
                })
                .map_err(|e| Error::Audio(format!("cannot spawn wasapi thread: {e}")))?;

            let (format, resolved_name, notice) = ready_rx
                .recv()
                .map_err(|_| Error::Audio("wasapi thread terminated during init".into()))??;

            Ok(Self {
                format,
                device_name: resolved_name,
                notice,
                invalidated,
                tx: Some(cmd_tx),
                thread: Some(handle),
            })
        }
    }

    fn find_wasapi_device(device_name: Option<&str>) -> Result<(wasapi::Device, Option<String>)> {
        if let Some(target) = device_name.filter(|s| !s.trim().is_empty()) {
            if let Ok(collection) = DeviceCollection::new(&Direction::Render) {
                for dev in &collection {
                    if let Ok(d) = dev {
                        if d.get_friendlyname().ok().as_deref() == Some(target) {
                            return Ok((d, Some(target.to_string())));
                        }
                    }
                }
            }
        }
        let dev = wasapi::get_default_device(&Direction::Render)
            .map_err(|e| Error::Audio(format!("no WASAPI default render device: {e}")))?;
        let name = dev.get_friendlyname().ok();
        Ok((dev, name))
    }

    pub(super) fn detect_wire_format(wave_fmt: &WaveFormat) -> Result<(WireSampleFormat, u16)> {
        let store_bits = wave_fmt.get_bitspersample();
        let valid_bits = wave_fmt.get_validbitspersample();
        let subfmt = wave_fmt
            .get_subformat()
            .map_err(|e| Error::Audio(format!("unknown WASAPI subformat: {e}")))?;
        match (store_bits, subfmt) {
            (16, SampleType::Int) => Ok((WireSampleFormat::S16, 16)),
            (24, SampleType::Int) => Ok((WireSampleFormat::S24Packed, 24)),
            (32, SampleType::Int) => Ok((WireSampleFormat::S24In32, valid_bits.max(24))),
            (32, SampleType::Float) => Ok((WireSampleFormat::F32, 32)),
            _ => Err(Error::Audio(format!(
                "unsupported WASAPI wire format: {store_bits}-bit {subfmt:?}"
            ))),
        }
    }

    /// Initializes an exclusive event-driven WASAPI client, handling `AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED`
    /// with the documented fresh-client aligned-period retry.
    fn init_exclusive_client(device: &wasapi::Device, wave_fmt: &WaveFormat) -> Result<ActiveClient> {
        let mut client = device
            .get_iaudioclient()
            .map_err(|e| Error::Audio(format!("WASAPI activate failed: {e}")))?;
        let (def_period, _) = client
            .get_periods()
            .map_err(|e| Error::Audio(format!("WASAPI get_periods failed: {e}")))?;
        let period = def_period.max(100_000); // at least 10 ms default period

        let init_res = client.initialize_client(
            wave_fmt,
            period,
            &Direction::Render,
            &ShareMode::Exclusive,
            false,
        );

        let client = match init_res {
            Ok(()) => client,
            Err(err) => {
                let msg = err.to_string();
                if msg.contains(AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED_STR)
                    || msg.contains("BUFFER_SIZE_NOT_ALIGNED")
                {
                    let aligned_frames = client
                        .get_bufferframecount()
                        .map_err(|e| Error::Audio(format!("WASAPI aligned buffer query failed: {e}")))?;
                    drop(client);
                    let aligned_period =
                        aligned_period_hns(aligned_frames, wave_fmt.get_samplespersec());
                    let mut fresh = device
                        .get_iaudioclient()
                        .map_err(|e| Error::Audio(format!("WASAPI reactivate failed: {e}")))?;
                    fresh
                        .initialize_client(
                            wave_fmt,
                            aligned_period,
                            &Direction::Render,
                            &ShareMode::Exclusive,
                            false,
                        )
                        .map_err(|e| Error::Audio(format!("WASAPI aligned init failed: {e}")))?;
                    fresh
                } else {
                    return Err(Error::Audio(format!("WASAPI exclusive init failed: {err}")));
                }
            }
        };

        let event = client
            .set_get_eventhandle()
            .map_err(|e| Error::Audio(format!("WASAPI event handle failed: {e}")))?;
        let buffer_frames = client
            .get_bufferframecount()
            .map_err(|e| Error::Audio(format!("WASAPI buffer frame count failed: {e}")))?
            as usize;
        let render = client
            .get_audiorenderclient()
            .map_err(|e| Error::Audio(format!("WASAPI render client failed: {e}")))?;

        Ok(ActiveClient {
            client,
            render,
            event,
            buffer_frames,
            started: false,
        })
    }

    fn open_and_init_exclusive(
        requested: PcmFormat,
        device_name: Option<&str>,
    ) -> Result<(
        Option<String>,
        WireSampleFormat,
        WaveFormat,
        PcmFormat,
        Option<OutputNotice>,
        ActiveClient,
    )> {
        let (device, resolved_name) = find_wasapi_device(device_name)?;
        let sr = requested.sample_rate as usize;
        let ch = requested.channels as usize;

        let candidates: &[(usize, usize, SampleType)] = if requested.bits_per_sample > 16 {
            &[
                (32, 24, SampleType::Int),
                (24, 24, SampleType::Int),
                (32, 32, SampleType::Float),
                (16, 16, SampleType::Int),
            ]
        } else {
            &[
                (16, 16, SampleType::Int),
                (32, 24, SampleType::Int),
                (24, 24, SampleType::Int),
                (32, 32, SampleType::Float),
            ]
        };

        let mut last_err = None;
        for &(store, valid, ref stype) in candidates {
            let probe_client = match device.get_iaudioclient() {
                Ok(c) => c,
                Err(e) => {
                    last_err = Some(e.to_string());
                    continue;
                }
            };
            let candidate = WaveFormat::new(store, valid, stype, sr, ch, None);
            let matched = match probe_client.is_supported_exclusive_with_quirks(&candidate) {
                Ok(m) => m,
                Err(_) => continue,
            };
            drop(probe_client);

            let (wire, bits) = match detect_wire_format(&matched) {
                Ok(v) => v,
                Err(e) => {
                    last_err = Some(e.to_string());
                    continue;
                }
            };

            match init_exclusive_client(&device, &matched) {
                Ok(active) => {
                    let notice = if requested.bits_per_sample > 16 && bits == 16 {
                        Some(OutputNotice::ExclusiveDithered16Bit)
                    } else {
                        None
                    };
                    let pcm = PcmFormat::new(
                        matched.get_samplespersec(),
                        matched.get_nchannels(),
                        bits,
                    );
                    return Ok((resolved_name, wire, matched, pcm, notice, active));
                }
                Err(e) => {
                    last_err = Some(e.to_string());
                }
            }
        }

        Err(Error::Audio(format!(
            "WASAPI exclusive refused {} Hz / {} ch / {}-bit{}",
            requested.sample_rate,
            requested.channels,
            requested.bits_per_sample,
            last_err
                .map(|e| format!(" ({e})"))
                .unwrap_or_default()
        )))
    }

    #[allow(clippy::too_many_arguments)]
    fn run_wasapi_loop(
        device_name: Option<String>,
        wire: WireSampleFormat,
        wave_fmt: WaveFormat,
        pcm_format: PcmFormat,
        dither_16: bool,
        initial_client: ActiveClient,
        mut callback: AudioRenderCallback,
        cmd_rx: mpsc::Receiver<Cmd>,
        invalidated: Arc<AtomicBool>,
    ) {
        let mut active: Option<ActiveClient> = Some(initial_client);
        let mut playing = false;
        let mut consecutive_timeouts: u32 = 0;
        let mut float_buf = Vec::<f32>::new();
        let mut byte_buf = Vec::<u8>::new();
        let mut dither = TpdfDither::default();
        let channels = pcm_format.channels as usize;

        let fill_and_write = |ac: &ActiveClient,
                              cb: &mut AudioRenderCallback,
                              fbuf: &mut Vec<f32>,
                              bbuf: &mut Vec<u8>,
                              dith: &mut TpdfDither|
         -> bool {
            let sample_count = ac.buffer_frames * channels;
            if fbuf.len() != sample_count {
                fbuf.resize(sample_count, 0.0);
            }
            (cb)(fbuf);
            encode_wire_samples(wire, fbuf, bbuf, dith, dither_16);
            ac.render.write_to_device(ac.buffer_frames, bbuf, None).is_ok()
        };

        loop {
            let cmd = if playing {
                cmd_rx.try_recv().ok()
            } else {
                match cmd_rx.recv() {
                    Ok(c) => Some(c),
                    Err(_) => break,
                }
            };

            if let Some(c) = cmd {
                match c {
                    Cmd::Play => {
                        consecutive_timeouts = 0;
                        if active.is_none() {
                            if let Ok((dev, _)) = find_wasapi_device(device_name.as_deref()) {
                                active = init_exclusive_client(&dev, &wave_fmt).ok();
                            }
                        }
                        if let Some(ac) = active.as_mut() {
                            if !ac.started {
                                // WASAPI event-driven exclusive mode requires pre-rolling one full buffer before Start()
                                if fill_and_write(ac, &mut callback, &mut float_buf, &mut byte_buf, &mut dither)
                                    && ac.client.start_stream().is_ok()
                                {
                                    ac.started = true;
                                    playing = true;
                                } else {
                                    invalidated.store(true, Ordering::Release);
                                    playing = false;
                                    active = None;
                                }
                            } else {
                                playing = true;
                            }
                        } else {
                            invalidated.store(true, Ordering::Release);
                        }
                    }
                    Cmd::Pause => {
                        playing = false;
                        consecutive_timeouts = 0;
                        // Stop and release the exclusive client so other apps can use the DAC while paused
                        if let Some(ac) = active.take() {
                            if ac.started {
                                let _ = ac.client.stop_stream();
                            }
                        }
                    }
                    Cmd::Close => {
                        if let Some(ac) = active.take() {
                            if ac.started {
                                let _ = ac.client.stop_stream();
                            }
                        }
                        break;
                    }
                }
            }

            if playing {
                let mut device_lost = false;
                if let Some(ac) = active.as_ref() {
                    if ac.event.wait_for_event(50).is_ok() {
                        consecutive_timeouts = 0;
                        if !fill_and_write(ac, &mut callback, &mut float_buf, &mut byte_buf, &mut dither) {
                            device_lost = true;
                        }
                    } else {
                        consecutive_timeouts = consecutive_timeouts.saturating_add(1);
                        if consecutive_timeouts >= 10 {
                            consecutive_timeouts = 0;
                            if ac.client.get_current_padding().is_err() {
                                device_lost = true;
                            }
                        }
                    }
                }
                if device_lost {
                    // Device lost/error — mark invalidated and stop cleanly
                    invalidated.store(true, Ordering::Release);
                    playing = false;
                    if let Some(dropped) = active.take() {
                        let _ = dropped.client.stop_stream();
                    }
                }
            }
        }
    }

    impl AudioOutputStream for WasapiExclusiveStream {
        fn format(&self) -> PcmFormat {
            self.format
        }

        fn is_exclusive(&self) -> bool {
            true
        }

        fn device_name(&self) -> Option<&str> {
            self.device_name.as_deref()
        }

        fn notice(&self) -> Option<OutputNotice> {
            self.notice.clone()
        }

        fn is_invalidated(&self) -> bool {
            self.invalidated.load(Ordering::Acquire)
        }

        fn play(&mut self) -> Result<()> {
            if let Some(tx) = &self.tx {
                let _ = tx.send(Cmd::Play);
            }
            Ok(())
        }

        fn pause(&mut self) -> Result<()> {
            if let Some(tx) = &self.tx {
                let _ = tx.send(Cmd::Pause);
            }
            Ok(())
        }

        fn close(&mut self) {
            if let Some(tx) = self.tx.take() {
                let _ = tx.send(Cmd::Close);
            }
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
        }
    }

    impl Drop for WasapiExclusiveStream {
        fn drop(&mut self) {
            self.close();
        }
    }
}

#[cfg(target_os = "windows")]
use wasapi_exclusive::WasapiExclusiveStream;

/// Real-time silent audio output (no sound card required — great for CLI `--null` / headless tests).
pub struct NullAudioProvider;

impl AudioOutputProvider for NullAudioProvider {
    fn list_devices(&self) -> Result<Vec<AudioDeviceInfo>> {
        Ok(vec![AudioDeviceInfo {
            id: "null".into(),
            name: "Null Output".into(),
            is_default: true,
        }])
    }

    fn open_stream(
        &self,
        requested: PcmFormat,
        _device_name: Option<&str>,
        exclusive: bool,
        mut callback: AudioRenderCallback,
    ) -> Result<Box<dyn AudioOutputStream>> {
        let playing = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let p_flag = Arc::clone(&playing);
        let s_flag = Arc::clone(&stop);

        let handle = thread::Builder::new()
            .name("musicspin-null-out".into())
            .spawn(move || {
                let block_ms = 10u64;
                let frames = ((requested.sample_rate as u64 * block_ms) / 1000).max(1) as usize;
                let mut buf = vec![0.0_f32; frames * requested.channels as usize];
                while !s_flag.load(Ordering::Relaxed) {
                    if p_flag.load(Ordering::Relaxed) {
                        callback(&mut buf);
                    }
                    thread::sleep(Duration::from_millis(block_ms));
                }
            })
            .map_err(|e| Error::Audio(format!("cannot spawn null audio thread: {e}")))?;

        Ok(Box::new(NullStream {
            format: requested,
            exclusive,
            playing,
            stop,
            thread: Some(handle),
        }))
    }
}

struct NullStream {
    format: PcmFormat,
    exclusive: bool,
    playing: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl AudioOutputStream for NullStream {
    fn format(&self) -> PcmFormat {
        self.format
    }

    fn is_exclusive(&self) -> bool {
        self.exclusive
    }

    fn device_name(&self) -> Option<&str> {
        Some("Null Output")
    }

    fn notice(&self) -> Option<OutputNotice> {
        None
    }

    fn play(&mut self) -> Result<()> {
        self.playing.store(true, Ordering::Release);
        Ok(())
    }

    fn pause(&mut self) -> Result<()> {
        self.playing.store(false, Ordering::Release);
        Ok(())
    }

    fn close(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for NullStream {
    fn drop(&mut self) {
        self.close();
    }
}

/// Deterministic, pull-driven audio output provider for unit & integration tests.
/// Captures every rendered sample and lets tests assert exact gapless transitions and format reopens.
#[derive(Clone, Default)]
pub struct CaptureAudioProvider {
    state: Arc<Mutex<CaptureState>>,
}

struct CaptureState {
    force_shared_rate: Option<u32>,
    refuse_exclusive: bool,
    opened_formats: Vec<(PcmFormat, bool)>,
    opened_devices: Vec<(Option<String>, String)>,
    default_device: DefaultDeviceProbe,
    active_invalidated: Option<Arc<AtomicBool>>,
    fail_next_opens: usize,
    active_callback: Option<AudioRenderCallback>,
    active_format: Option<PcmFormat>,
    playing: bool,
    captured: Vec<f32>,
}

impl Default for CaptureState {
    fn default() -> Self {
        Self {
            force_shared_rate: None,
            refuse_exclusive: false,
            opened_formats: Vec::new(),
            opened_devices: Vec::new(),
            default_device: DefaultDeviceProbe::Unavailable,
            active_invalidated: None,
            fail_next_opens: 0,
            active_callback: None,
            active_format: None,
            playing: false,
            captured: Vec::new(),
        }
    }
}

impl CaptureAudioProvider {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_shared_rate(rate: u32) -> Self {
        let p = Self::new();
        p.state.lock().unwrap().force_shared_rate = Some(rate);
        p
    }

    pub fn with_refuse_exclusive(self) -> Self {
        self.state.lock().unwrap().refuse_exclusive = true;
        self
    }

    pub fn set_default_device(&self, id: &str, name: &str) {
        self.state.lock().unwrap().default_device = DefaultDeviceProbe::Device(AudioDeviceInfo {
            id: id.to_string(),
            name: name.to_string(),
            is_default: true,
        });
    }

    pub fn clear_default_device(&self) {
        self.state.lock().unwrap().default_device = DefaultDeviceProbe::NoDevice;
    }

    pub fn invalidate_active_stream(&self) {
        if let Some(flag) = self.state.lock().unwrap().active_invalidated.as_ref() {
            flag.store(true, Ordering::Release);
        }
    }

    pub fn fail_next_opens(&self, count: usize) {
        self.state.lock().unwrap().fail_next_opens = count;
    }

    pub fn opened_devices(&self) -> Vec<(Option<String>, String)> {
        self.state.lock().unwrap().opened_devices.clone()
    }

    /// Deterministically pulls `frames` interleaved frames from the active stream if playing.
    pub fn pull_frames(&self, frames: usize) -> Vec<f32> {
        let mut st = self.state.lock().unwrap();
        let Some(fmt) = st.active_format else {
            return Vec::new();
        };
        if !st.playing {
            return Vec::new();
        }
        let mut buf = vec![0.0_f32; frames * fmt.channels as usize];
        if let Some(cb) = st.active_callback.as_mut() {
            (cb)(&mut buf);
        }
        st.captured.extend_from_slice(&buf);
        buf
    }

    pub fn captured_samples(&self) -> Vec<f32> {
        self.state.lock().unwrap().captured.clone()
    }

    pub fn clear_captured(&self) {
        self.state.lock().unwrap().captured.clear();
    }

    pub fn opened_formats(&self) -> Vec<(PcmFormat, bool)> {
        self.state.lock().unwrap().opened_formats.clone()
    }
}

impl AudioOutputProvider for CaptureAudioProvider {
    fn list_devices(&self) -> Result<Vec<AudioDeviceInfo>> {
        let st = self.state.lock().unwrap();
        match &st.default_device {
            DefaultDeviceProbe::Device(dev) => Ok(vec![dev.clone()]),
            DefaultDeviceProbe::NoDevice => Ok(Vec::new()),
            DefaultDeviceProbe::Unavailable => Ok(vec![AudioDeviceInfo {
                id: "capture".into(),
                name: "Capture Test Device".into(),
                is_default: true,
            }]),
        }
    }

    fn default_device_probe(&self) -> DefaultDeviceProbe {
        self.state.lock().unwrap().default_device.clone()
    }

    fn open_stream(
        &self,
        requested: PcmFormat,
        device_name: Option<&str>,
        exclusive: bool,
        callback: AudioRenderCallback,
    ) -> Result<Box<dyn AudioOutputStream>> {
        let mut st = self.state.lock().unwrap();
        if st.fail_next_opens > 0 {
            st.fail_next_opens -= 1;
            return Err(Error::Audio("simulated device open failure".into()));
        }
        let resolved_name = if let Some(target) = device_name.filter(|s| !s.trim().is_empty()) {
            target.to_string()
        } else {
            match &st.default_device {
                DefaultDeviceProbe::Device(dev) => dev.name.clone(),
                DefaultDeviceProbe::NoDevice => {
                    return Err(Error::Audio("no default output audio device".into()));
                }
                DefaultDeviceProbe::Unavailable => "Capture Test Device".to_string(),
            }
        };

        let (is_excl, notice) = if exclusive && st.refuse_exclusive {
            (
                false,
                Some(OutputNotice::ExclusiveFellBackToShared {
                    reason: "simulated exclusive refusal".into(),
                }),
            )
        } else {
            (exclusive, None)
        };

        let opened = if !is_excl {
            PcmFormat::new(
                st.force_shared_rate.unwrap_or(requested.sample_rate),
                requested.channels,
                32,
            )
        } else {
            requested
        };

        let invalidated = Arc::new(AtomicBool::new(false));
        st.opened_formats.push((opened, is_excl));
        st.opened_devices
            .push((device_name.map(str::to_string), resolved_name.clone()));
        st.active_invalidated = Some(Arc::clone(&invalidated));
        st.active_format = Some(opened);
        st.active_callback = Some(callback);
        st.playing = false;

        Ok(Box::new(CaptureStream {
            state: Arc::clone(&self.state),
            format: opened,
            device_name: resolved_name,
            is_exclusive: is_excl,
            notice,
            invalidated,
        }))
    }
}

struct CaptureStream {
    state: Arc<Mutex<CaptureState>>,
    format: PcmFormat,
    device_name: String,
    is_exclusive: bool,
    notice: Option<OutputNotice>,
    invalidated: Arc<AtomicBool>,
}

impl AudioOutputStream for CaptureStream {
    fn format(&self) -> PcmFormat {
        self.format
    }

    fn is_exclusive(&self) -> bool {
        self.is_exclusive
    }

    fn device_name(&self) -> Option<&str> {
        Some(self.device_name.as_str())
    }

    fn notice(&self) -> Option<OutputNotice> {
        self.notice.clone()
    }

    fn is_invalidated(&self) -> bool {
        self.invalidated.load(Ordering::Acquire)
    }

    fn supports_fade_wait(&self) -> bool {
        false
    }

    fn play(&mut self) -> Result<()> {
        self.state.lock().unwrap().playing = true;
        Ok(())
    }

    fn pause(&mut self) -> Result<()> {
        self.state.lock().unwrap().playing = false;
        Ok(())
    }

    fn close(&mut self) {
        let mut st = self.state.lock().unwrap();
        st.playing = false;
        st.active_callback = None;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use super::*;

    #[test]
    fn null_audio_provider_lifecycle_and_pause_gating() {
        let provider = NullAudioProvider;
        let devices = provider.list_devices().unwrap();
        assert_eq!(devices.len(), 1);
        assert!(devices[0].is_default);
        assert_eq!(devices[0].id, "null");

        let calls = Arc::new(AtomicUsize::new(0));
        let cb_calls = Arc::clone(&calls);
        let req = PcmFormat::new(48_000, 2, 24);
        let mut stream = provider
            .open_stream(
                req,
                None,
                true,
                Box::new(move |buf| {
                    assert_eq!(buf.len() % 2, 0);
                    buf.fill(0.0);
                    cb_calls.fetch_add(1, Ordering::Relaxed);
                }),
            )
            .unwrap();

        assert_eq!(stream.format(), req);
        assert!(stream.is_exclusive());
        assert!(stream.notice().is_none());

        // Must not call callback before play()
        thread::sleep(Duration::from_millis(35));
        assert_eq!(calls.load(Ordering::Relaxed), 0);

        stream.play().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_millis(500);
        let mut after_play = 0;
        while std::time::Instant::now() < deadline {
            after_play = calls.load(Ordering::Relaxed);
            if after_play >= 2 {
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
        assert!(after_play >= 2, "expected null stream callbacks while playing, got {after_play}");

        stream.pause().unwrap();
        // Wait until any in-flight callback settles after pause()
        let settle_deadline = std::time::Instant::now() + Duration::from_millis(200);
        let mut paused_mark = calls.load(Ordering::Relaxed);
        while std::time::Instant::now() < settle_deadline {
            thread::sleep(Duration::from_millis(25));
            let next = calls.load(Ordering::Relaxed);
            if next == paused_mark {
                break;
            }
            paused_mark = next;
        }
        thread::sleep(Duration::from_millis(40));
        assert_eq!(
            calls.load(Ordering::Relaxed),
            paused_mark,
            "callbacks must stop while paused"
        );

        // close() is clean and idempotent
        stream.close();
        stream.close();
    }

    #[test]
    fn capture_audio_provider_exclusive_fallback_and_pull_gating() {
        // 1. Exclusive accepted: preserves requested rate & bit depth
        let cap = CaptureAudioProvider::new();
        assert_eq!(cap.list_devices().unwrap().len(), 1);
        let req = PcmFormat::new(96_000, 2, 24);
        let mut excl = cap
            .open_stream(
                req,
                Some("DAC"),
                true,
                Box::new(|buf| buf.fill(0.75)),
            )
            .unwrap();
        assert!(excl.is_exclusive());
        assert_eq!(excl.format(), req);
        assert!(excl.notice().is_none());
        // Pulling while paused yields nothing
        assert!(cap.pull_frames(16).is_empty());
        excl.play().unwrap();
        let pulled = cap.pull_frames(16);
        assert_eq!(pulled.len(), 32);
        assert!(pulled.iter().all(|&s| (s - 0.75).abs() < 1e-6));
        assert_eq!(cap.captured_samples().len(), 32);
        cap.clear_captured();
        assert!(cap.captured_samples().is_empty());
        excl.pause().unwrap();
        assert!(cap.pull_frames(16).is_empty());
        excl.close();

        // 2. Exclusive refused: falls back to shared rate + emits notice
        let fallback_cap = CaptureAudioProvider::with_shared_rate(48_000).with_refuse_exclusive();
        let mut shared = fallback_cap
            .open_stream(
                PcmFormat::new(44_100, 2, 16),
                None,
                true,
                Box::new(|buf| buf.fill(-0.25)),
            )
            .unwrap();
        assert!(!shared.is_exclusive());
        assert_eq!(shared.format(), PcmFormat::new(48_000, 2, 32));
        assert!(matches!(
            shared.notice(),
            Some(OutputNotice::ExclusiveFellBackToShared { .. })
        ));
        shared.play().unwrap();
        assert_eq!(fallback_cap.pull_frames(4), vec![-0.25_f32; 8]);
        assert_eq!(fallback_cap.opened_formats().len(), 1);
        shared.close();
        assert!(fallback_cap.pull_frames(4).is_empty());
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn wasapi_detect_wire_format_maps_all_valid_and_rejects_unsupported() {
        use crate::audio::dsp::WireSampleFormat;
        use wasapi::{SampleType, WaveFormat};

        let s16 = WaveFormat::new(16, 16, &SampleType::Int, 44_100, 2, None);
        assert_eq!(
            wasapi_exclusive::detect_wire_format(&s16).unwrap(),
            (WireSampleFormat::S16, 16)
        );

        let s24_packed = WaveFormat::new(24, 24, &SampleType::Int, 96_000, 2, None);
        assert_eq!(
            wasapi_exclusive::detect_wire_format(&s24_packed).unwrap(),
            (WireSampleFormat::S24Packed, 24)
        );

        let s24_in_32 = WaveFormat::new(32, 24, &SampleType::Int, 192_000, 2, None);
        assert_eq!(
            wasapi_exclusive::detect_wire_format(&s24_in_32).unwrap(),
            (WireSampleFormat::S24In32, 24)
        );

        let f32_fmt = WaveFormat::new(32, 32, &SampleType::Float, 48_000, 2, None);
        assert_eq!(
            wasapi_exclusive::detect_wire_format(&f32_fmt).unwrap(),
            (WireSampleFormat::F32, 32)
        );

        let bad_8bit = WaveFormat::new(8, 8, &SampleType::Int, 44_100, 2, None);
        assert!(wasapi_exclusive::detect_wire_format(&bad_8bit).is_err());

        let bad_64float = WaveFormat::new(64, 64, &SampleType::Float, 48_000, 2, None);
        assert!(wasapi_exclusive::detect_wire_format(&bad_64float).is_err());
    }
}
