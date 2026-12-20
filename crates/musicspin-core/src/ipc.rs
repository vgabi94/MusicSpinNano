use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use chrono::Utc;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::audio::dsp::{db_to_linear, linear_to_db};
use crate::audio::equalizer::{
    delete_user_preset, find_any_preset, matching_builtin_preset, save_user_preset,
    EqualizerSettings, BAND_COUNT, BAND_LABELS, BUILTIN_PRESETS, MAX_GAIN_DB,
    MAX_PREAMP_DB as EQ_MAX_PREAMP_DB, MIN_GAIN_DB, MIN_PREAMP_DB as EQ_MIN_PREAMP_DB,
};
use crate::audio::normalization::{
    NormalizationMode, NormalizationSettings, MAX_PREAMP_DB as NORM_MAX_PREAMP_DB,
    MAX_TARGET_LUFS, MIN_PREAMP_DB as NORM_MIN_PREAMP_DB, MIN_TARGET_LUFS,
};
use crate::db::{album_key, path_key, LibraryDb, TrackRecord};
use crate::playback::engine::{PlaybackEngine, PlaybackStatus};
use crate::playback::RepeatMode;
use crate::queue::PersistedQueue;
use crate::radio::RadioFilter;
use crate::settings::AppSettings;
use crate::{Error, Result};

const CONNECT_TIMEOUT: Duration = Duration::from_millis(500);
const IO_TIMEOUT: Duration = Duration::from_secs(5);
const HANDLER_REPLY_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;
const MAX_IPC_WORKERS: usize = 8;
const MAX_IPC_QUEUED_CONNECTIONS: usize = 16;
const MIN_VOLUME_DB: f64 = -60.0;

fn default_true() -> bool {
    true
}

/// Discovery metadata written atomically to `<data_dir>/ipc.json` while a live player is running.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IpcEndpoint {
    pub pid: u32,
    pub port: u16,
    pub token: String,
    pub version: String,
    pub started_at: String,
}

impl IpcEndpoint {
    pub fn load(path: &Path) -> Result<Option<Self>> {
        if !path.exists() {
            return Ok(None);
        }
        let raw = std::fs::read_to_string(path)?;
        let ep = serde_json::from_str(&raw)?;
        Ok(Some(ep))
    }

    pub fn save_atomic(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension(format!("json.tmp.{}", self.pid));
        let json = serde_json::to_string_pretty(self)?;
        std::fs::write(&tmp, json)?;
        if path.exists() {
            let _ = std::fs::remove_file(path);
        }
        std::fs::rename(&tmp, path)?;
        Ok(())
    }
}

/// Authenticated JSON-Lines request envelope sent over loopback IPC.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IpcRequest {
    pub token: String,
    pub command: IpcCommand,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum IpcCommand {
    Ping,
    Status,
    Queue,
    Play {
        #[serde(default)]
        targets: Vec<String>,
        #[serde(default)]
        shuffle: bool,
        #[serde(default)]
        start_index: usize,
    },
    QueueAdd {
        targets: Vec<String>,
        #[serde(default)]
        play_next: bool,
    },
    QueueRemove {
        index: usize,
    },
    QueueMove {
        from: usize,
        to: usize,
    },
    QueueClear,
    QueueSelect {
        index: usize,
        #[serde(default = "default_true")]
        auto_play: bool,
    },
    Pause,
    Resume,
    Toggle,
    Stop,
    Next,
    Prev,
    Seek {
        target: String,
    },
    Volume {
        #[serde(default)]
        value: Option<String>,
    },
    Mute {
        #[serde(default)]
        muted: Option<bool>,
    },
    Repeat {
        #[serde(default)]
        mode: Option<String>,
    },
    Shuffle {
        #[serde(default)]
        enabled: Option<bool>,
    },
    Normalize {
        #[serde(default)]
        mode: Option<String>,
        #[serde(default)]
        target_lufs: Option<f64>,
        #[serde(default)]
        preamp_db: Option<f64>,
    },
    Eq {
        action: EqIpcAction,
    },
    RadioStart {
        filter: RadioFilter,
    },
    RadioEnd,
    LibraryScan,
    Quit,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum EqIpcAction {
    Show,
    On,
    Off,
    SetBand { band: String, db: f64 },
    Preamp { db: f64 },
    Preset { name: String },
    SavePreset { name: String },
    DeletePreset { name: String },
    Flat,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IpcResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
}

impl IpcResponse {
    pub fn ok(data: Value) -> Self {
        Self {
            ok: true,
            data: Some(data),
            error: None,
            error_code: None,
        }
    }

    pub fn ok_serializable<T: Serialize>(value: &T) -> Self {
        match serde_json::to_value(value) {
            Ok(data) => Self::ok(data),
            Err(e) => Self::err("serialization_error", e.to_string()),
        }
    }

    pub fn err(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            ok: false,
            data: None,
            error: Some(message.into()),
            error_code: Some(code.into()),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EqualizerStatusPayload {
    pub enabled: bool,
    pub preset: Option<String>,
    pub preset_label: String,
    pub preamp_db: f64,
    pub headroom_db: f64,
    pub gains: [f64; BAND_COUNT],
    pub band_labels: Vec<String>,
    pub builtin_presets: Vec<String>,
    #[serde(default)]
    pub user_presets: Vec<String>,
}

impl EqualizerStatusPayload {
    pub fn from_settings(
        eq: &EqualizerSettings,
        app: &AppSettings,
        sample_rate: u32,
    ) -> Self {
        let user_presets = app
            .equalizer_presets
            .as_ref()
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default();
        Self {
            enabled: eq.enabled,
            preset: eq.preset.clone(),
            preset_label: eq.display_preset_label(),
            preamp_db: eq.preamp_db,
            headroom_db: eq.headroom_db(sample_rate),
            gains: eq.gains,
            band_labels: BAND_LABELS.iter().map(|s| (*s).to_string()).collect(),
            builtin_presets: BUILTIN_PRESETS.iter().map(|p| p.id.to_string()).collect(),
            user_presets,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveStatusPayload {
    pub playback: PlaybackStatus,
    pub volume_pct: f64,
    pub muted: bool,
    pub volume_in_decibels: bool,
    pub equalizer: EqualizerStatusPayload,
    pub normalization: NormalizationSettings,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueueItemPayload {
    pub index: usize,
    pub position: usize,
    pub current: bool,
    pub is_radio_pick: bool,
    pub track_id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration_seconds: f64,
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueueListPayload {
    pub current_index: Option<usize>,
    pub count: usize,
    pub is_radio: bool,
    pub items: Vec<QueueItemPayload>,
}

/// Flags indicating which subsystems were mutated by `dispatch_ipc_command`, so a GUI host can
/// refresh only the relevant views/controls immediately.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LiveMutation {
    pub playback: bool,
    pub volume: bool,
    pub settings: bool,
    pub equalizer: bool,
    pub library: bool,
    pub quit: bool,
}

pub struct LiveControlContext<'a> {
    pub engine: &'a mut PlaybackEngine,
    pub db: &'a LibraryDb,
    pub settings: &'a mut AppSettings,
    pub settings_path: &'a Path,
    pub volume_pct: &'a mut f64,
    pub muted: &'a mut bool,
}

/// Reply handle paired with a `PendingIpcCall`.
pub struct IpcResponder {
    reply_tx: mpsc::SyncSender<IpcResponse>,
}

impl IpcResponder {
    pub fn respond(self, response: IpcResponse) {
        let _ = self.reply_tx.send(response);
    }
}

/// A single authenticated IPC call waiting to be processed on the owner thread (e.g., Slint UI).
pub struct PendingIpcCall {
    pub command: IpcCommand,
    reply_tx: mpsc::SyncSender<IpcResponse>,
}

impl PendingIpcCall {
    pub fn into_parts(self) -> (IpcCommand, IpcResponder) {
        (
            self.command,
            IpcResponder {
                reply_tx: self.reply_tx,
            },
        )
    }

    pub fn respond(self, response: IpcResponse) {
        let _ = self.reply_tx.send(response);
    }
}

struct IpcPoolQueue {
    pending: VecDeque<TcpStream>,
    spawned_workers: usize,
    idle_workers: usize,
    busy_workers: usize,
    closed: bool,
}

struct IpcWorkerPool {
    queue: Mutex<IpcPoolQueue>,
    cvar: Condvar,
    max_workers: usize,
    max_queued: usize,
}

impl IpcWorkerPool {
    fn new(max_workers: usize, max_queued: usize) -> Arc<Self> {
        let max_workers = max_workers.max(1);
        Arc::new(Self {
            queue: Mutex::new(IpcPoolQueue {
                pending: VecDeque::with_capacity(max_queued),
                spawned_workers: 0,
                idle_workers: 0,
                busy_workers: 0,
                closed: false,
            }),
            cvar: Condvar::new(),
            max_workers,
            max_queued,
        })
    }

    fn dispatch<F>(self: &Arc<Self>, stream: TcpStream, token: &Arc<String>, handler: &Arc<F>)
    where
        F: Fn(IpcCommand) -> IpcResponse + Send + Sync + 'static,
    {
        let (should_spawn, should_notify) = {
            let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            if q.closed {
                return;
            }
            let max_in_flight = self.max_workers.saturating_add(self.max_queued);
            if q.busy_workers.saturating_add(q.pending.len()) >= max_in_flight {
                drop(q);
                reject_busy(stream);
                return;
            }
            q.pending.push_back(stream);
            let need_spawn =
                q.pending.len() > q.idle_workers && q.spawned_workers < self.max_workers;
            if need_spawn {
                q.spawned_workers += 1;
            }
            let notify = q.idle_workers > 0;
            (need_spawn, notify)
        };

        if should_notify {
            self.cvar.notify_one();
        }
        if should_spawn {
            let pool = Arc::clone(self);
            let token_c = Arc::clone(token);
            let handler_c = Arc::clone(handler);
            if thread::Builder::new()
                .name("musicspin-ipc-worker".into())
                .spawn(move || {
                    worker_loop(pool, token_c, handler_c);
                })
                .is_err()
            {
                let orphan = {
                    let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
                    q.spawned_workers = q.spawned_workers.saturating_sub(1);
                    if q.spawned_workers == 0 {
                        q.pending.pop_back()
                    } else {
                        None
                    }
                };
                if let Some(s) = orphan {
                    reject_busy(s);
                }
            }
        }
    }

    fn close(&self) {
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        q.closed = true;
        q.pending.clear();
        self.cvar.notify_all();
    }

    #[cfg(test)]
    fn spawned_workers(&self) -> usize {
        self.queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .spawned_workers
    }
}

struct WorkerGuard {
    pool: Arc<IpcWorkerPool>,
}

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        let mut q = self.pool.queue.lock().unwrap_or_else(|e| e.into_inner());
        q.spawned_workers = q.spawned_workers.saturating_sub(1);
    }
}

struct BusyGuard<'a> {
    pool: &'a IpcWorkerPool,
}

impl Drop for BusyGuard<'_> {
    fn drop(&mut self) {
        let mut q = self.pool.queue.lock().unwrap_or_else(|e| e.into_inner());
        q.busy_workers = q.busy_workers.saturating_sub(1);
    }
}

fn worker_loop<F>(pool: Arc<IpcWorkerPool>, expected_token: Arc<String>, handler: Arc<F>)
where
    F: Fn(IpcCommand) -> IpcResponse + Send + Sync + 'static,
{
    let _worker_guard = WorkerGuard {
        pool: Arc::clone(&pool),
    };
    loop {
        let stream = {
            let mut q = pool.queue.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(s) = q.pending.pop_front() {
                    q.busy_workers += 1;
                    break Some(s);
                }
                if q.closed {
                    break None;
                }
                q.idle_workers += 1;
                q = pool.cvar.wait(q).unwrap_or_else(|e| e.into_inner());
                q.idle_workers = q.idle_workers.saturating_sub(1);
            }
        };
        let Some(stream) = stream else {
            break;
        };
        let _busy_guard = BusyGuard { pool: &pool };
        handle_connection(stream, &expected_token, &*handler);
    }
}

fn reject_busy(mut stream: TcpStream) {
    use std::io::Read as _;
    let _ = stream.set_nonblocking(true);
    let mut discard = [0u8; 4096];
    let _ = stream.read(&mut discard);
    let resp = IpcResponse::err("server_busy", "too many concurrent IPC connections");
    if let Ok(encoded) = serde_json::to_string(&resp) {
        let mut buf = encoded.into_bytes();
        buf.push(b'\n');
        let _ = stream.write_all(&buf);
    }
    let _ = stream.shutdown(Shutdown::Write);
}

/// Loopback-only authenticated JSON-Lines IPC server.
///
/// Uses a bounded worker pool and bounded pending connection queue so incoming connection floods
/// cannot spawn unbounded OS threads. Automatically cleans up its `<data_dir>/ipc.json` endpoint
/// file on drop (only when the file on disk still matches this server's token).
pub struct IpcServer {
    endpoint: IpcEndpoint,
    endpoint_path: PathBuf,
    stop: Arc<AtomicBool>,
    pool: Arc<IpcWorkerPool>,
    accept_thread: Option<JoinHandle<()>>,
}

impl IpcServer {
    /// Starts an IPC server forwarding each authenticated command onto an `mpsc::Receiver`.
    /// If `on_request` is provided, it is invoked right after queueing a request so an event loop
    /// (such as Slint's UI thread) can wake up immediately.
    pub fn start_channel(
        endpoint_path: PathBuf,
        on_request: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<(Self, mpsc::Receiver<PendingIpcCall>)> {
        let (tx, rx) = mpsc::channel::<PendingIpcCall>();
        let server = Self::start_with_handler(endpoint_path, move |cmd| {
            let (reply_tx, reply_rx) = mpsc::sync_channel::<IpcResponse>(1);
            if tx
                .send(PendingIpcCall {
                    command: cmd,
                    reply_tx,
                })
                .is_err()
            {
                return IpcResponse::err("player_shutting_down", "player is shutting down");
            }
            if let Some(wake) = &on_request {
                wake();
            }
            match reply_rx.recv_timeout(HANDLER_REPLY_TIMEOUT) {
                Ok(resp) => resp,
                Err(_) => IpcResponse::err("timeout", "player did not reply in time"),
            }
        })?;
        Ok((server, rx))
    }

    /// Starts an IPC server invoking `handler` directly for each authenticated request.
    pub fn start_with_handler<F>(endpoint_path: PathBuf, handler: F) -> Result<Self>
    where
        F: Fn(IpcCommand) -> IpcResponse + Send + Sync + 'static,
    {
        Self::start_with_handler_and_limits(
            endpoint_path,
            MAX_IPC_WORKERS,
            MAX_IPC_QUEUED_CONNECTIONS,
            handler,
        )
    }

    fn start_with_handler_and_limits<F>(
        endpoint_path: PathBuf,
        max_workers: usize,
        max_queued: usize,
        handler: F,
    ) -> Result<Self>
    where
        F: Fn(IpcCommand) -> IpcResponse + Send + Sync + 'static,
    {
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))?;
        let port = listener.local_addr()?.port();
        let endpoint = IpcEndpoint {
            pid: std::process::id(),
            port,
            token: generate_token(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            started_at: Utc::now().to_rfc3339(),
        };
        endpoint.save_atomic(&endpoint_path)?;

        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);
        let pool = IpcWorkerPool::new(max_workers, max_queued);
        let pool_clone = Arc::clone(&pool);
        let token = Arc::new(endpoint.token.clone());
        let handler = Arc::new(handler);

        let accept_thread = thread::Builder::new()
            .name("musicspin-ipc".into())
            .spawn(move || {
                for incoming in listener.incoming() {
                    if stop_clone.load(Ordering::Acquire) {
                        break;
                    }
                    let Ok(stream) = incoming else {
                        if stop_clone.load(Ordering::Acquire) {
                            break;
                        }
                        continue;
                    };
                    if stop_clone.load(Ordering::Acquire) {
                        break;
                    }
                    pool_clone.dispatch(stream, &token, &handler);
                }
            })
            .map_err(Error::Io)?;

        Ok(Self {
            endpoint,
            endpoint_path,
            stop,
            pool,
            accept_thread: Some(accept_thread),
        })
    }

    pub fn endpoint(&self) -> &IpcEndpoint {
        &self.endpoint
    }

    pub fn endpoint_path(&self) -> &Path {
        &self.endpoint_path
    }
}

impl Drop for IpcServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // Unblock `listener.incoming()` cleanly.
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, self.endpoint.port));
        let _ = TcpStream::connect_timeout(&addr, Duration::from_millis(100));
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
        self.pool.close();
        // Only remove ipc.json if it still belongs to this server instance.
        if let Ok(Some(current)) = IpcEndpoint::load(&self.endpoint_path) {
            if current.token == self.endpoint.token {
                let _ = std::fs::remove_file(&self.endpoint_path);
            }
        }
    }
}

fn handle_connection<F>(stream: TcpStream, expected_token: &str, handler: &F)
where
    F: Fn(IpcCommand) -> IpcResponse,
{
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    let Ok(mut writer) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(stream);
    let resp = match read_bounded_line(&mut reader, MAX_LINE_BYTES) {
        Ok(Some(line)) => match serde_json::from_str::<IpcRequest>(&line) {
            Ok(req) => {
                if !constant_time_eq(req.token.as_bytes(), expected_token.as_bytes()) {
                    IpcResponse::err("unauthorized", "invalid IPC authentication token")
                } else {
                    handler(req.command)
                }
            }
            Err(e) => IpcResponse::err("invalid_json", format!("malformed IPC request: {e}")),
        },
        Ok(None) => return,
        Err(e) => IpcResponse::err("read_error", e.to_string()),
    };

    if let Ok(encoded) = serde_json::to_string(&resp) {
        let _ = writer.write_all(encoded.as_bytes());
        let _ = writer.write_all(b"\n");
        let _ = writer.flush();
    }
}

fn read_bounded_line<R: BufRead>(reader: &mut R, limit: usize) -> Result<Option<String>> {
    let mut buf = Vec::new();
    let mut total = 0usize;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            break;
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            if total + pos > limit {
                return Err(Error::InvalidArgument(format!(
                    "IPC message exceeds {limit} byte limit"
                )));
            }
            buf.extend_from_slice(&available[..pos]);
            reader.consume(pos + 1);
            break;
        }
        let chunk_len = available.len();
        if total + chunk_len > limit {
            return Err(Error::InvalidArgument(format!(
                "IPC message exceeds {limit} byte limit"
            )));
        }
        buf.extend_from_slice(available);
        total += chunk_len;
        reader.consume(chunk_len);
    }
    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(|e| Error::InvalidArgument(format!("IPC message is not valid UTF-8: {e}")))
}

fn generate_token() -> String {
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    let mut out = String::with_capacity(64);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Client helper for speaking to a live MusicSpinNano player via `<data_dir>/ipc.json`.
pub struct IpcClient;

impl IpcClient {
    /// Sends `command` to the live player described by `endpoint_path`.
    pub fn send(endpoint_path: &Path, command: IpcCommand) -> Result<IpcResponse> {
        let endpoint = IpcEndpoint::load(endpoint_path)?.ok_or_else(|| {
            Error::NotFound("no running MusicSpinNano player for this data directory".into())
        })?;
        Self::send_to_endpoint(&endpoint, command)
    }

    /// Sends `command` to an already-loaded `IpcEndpoint`.
    pub fn send_to_endpoint(endpoint: &IpcEndpoint, command: IpcCommand) -> Result<IpcResponse> {
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, endpoint.port));
        let mut stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT).map_err(|_| {
            Error::NotFound("MusicSpinNano player is not running (unreachable IPC endpoint)".into())
        })?;
        let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
        let _ = stream.set_write_timeout(Some(IO_TIMEOUT));

        let req = IpcRequest {
            token: endpoint.token.clone(),
            command,
        };
        let mut encoded = serde_json::to_string(&req)?;
        encoded.push('\n');
        stream.write_all(encoded.as_bytes())?;
        stream.flush()?;

        let mut reader = BufReader::new(stream);
        let line = read_bounded_line(&mut reader, MAX_LINE_BYTES)?.ok_or_else(|| {
            Error::Io(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "IPC server closed connection without a response",
            ))
        })?;
        let resp: IpcResponse = serde_json::from_str(&line)?;
        Ok(resp)
    }

    /// Checks whether a live player is currently reachable at `endpoint_path`.
    pub fn probe(endpoint_path: &Path) -> Option<IpcEndpoint> {
        let endpoint = IpcEndpoint::load(endpoint_path).ok().flatten()?;
        match Self::send_to_endpoint(&endpoint, IpcCommand::Ping) {
            Ok(resp) if resp.ok => Some(endpoint),
            _ => None,
        }
    }

    /// Queries and deserializes the live player status from `endpoint_path`.
    pub fn status(endpoint_path: &Path) -> Result<LiveStatusPayload> {
        let resp = Self::send(endpoint_path, IpcCommand::Status)?;
        if !resp.ok {
            return Err(Error::Audio(
                resp.error
                    .unwrap_or_else(|| "failed to query live player status".into()),
            ));
        }
        let data = resp
            .data
            .ok_or_else(|| Error::Audio("empty status response from live player".into()))?;
        let payload: LiveStatusPayload = serde_json::from_value(data)?;
        Ok(payload)
    }

    /// Queries and deserializes the live playback queue from `endpoint_path`.
    pub fn queue(endpoint_path: &Path) -> Result<QueueListPayload> {
        let resp = Self::send(endpoint_path, IpcCommand::Queue)?;
        if !resp.ok {
            return Err(Error::Audio(
                resp.error
                    .unwrap_or_else(|| "failed to query live player queue".into()),
            ));
        }
        let data = resp
            .data
            .ok_or_else(|| Error::Audio("empty queue response from live player".into()))?;
        let payload: QueueListPayload = serde_json::from_value(data)?;
        Ok(payload)
    }
}

/// Snapshot of an already-running player's live state captured right before taking over playback.
#[derive(Debug, Clone)]
pub struct LiveHandoverSnapshot {
    pub status: LiveStatusPayload,
    pub queue: QueueListPayload,
}

/// If another MusicSpinNano player (e.g. headless CLI `serve --ipc`) is already running for this
/// data directory, captures its live status & queue, instructs it to quit so it releases the audio
/// device, and waits briefly for it to exit before returning the snapshot.
pub fn capture_and_takeover_running_player(endpoint_path: &Path) -> Option<LiveHandoverSnapshot> {
    let ep = IpcClient::probe(endpoint_path)?;
    if ep.pid == std::process::id() {
        return None;
    }
    let status = IpcClient::status(endpoint_path).ok()?;
    let queue = IpcClient::queue(endpoint_path).ok()?;
    let _ = IpcClient::send_to_endpoint(&ep, IpcCommand::Quit);

    let deadline = std::time::Instant::now() + Duration::from_millis(600);
    while std::time::Instant::now() < deadline {
        if IpcClient::probe(endpoint_path).is_none() {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    Some(LiveHandoverSnapshot { status, queue })
}

/// Parses an EQ band selector: 1-based band index (`1`..=`10`) or centre frequency label
/// (`31.25`, `62.5`, `125`, `250`, `500`, `1k`, `2k`, `4k`, `8k`, `16k`, with optional `Hz`).
pub fn parse_eq_band(input: &str) -> Result<usize> {
    let cleaned = input
        .trim()
        .to_ascii_lowercase()
        .trim_end_matches("hz")
        .trim()
        .to_string();
    if cleaned.is_empty() {
        return Err(Error::InvalidArgument("EQ band cannot be empty".into()));
    }
    if let Ok(idx) = cleaned.parse::<usize>() {
        if (1..=BAND_COUNT).contains(&idx) {
            return Ok(idx - 1);
        }
    }
    let map = [
        ("31", 0),
        ("31.25", 0),
        ("32", 0),
        ("62", 1),
        ("62.5", 1),
        ("63", 1),
        ("64", 1),
        ("125", 2),
        ("250", 3),
        ("500", 4),
        ("1k", 5),
        ("1000", 5),
        ("2k", 6),
        ("2000", 6),
        ("4k", 7),
        ("4000", 7),
        ("8k", 8),
        ("8000", 8),
        ("16k", 9),
        ("16000", 9),
    ];
    for &(key, idx) in &map {
        if cleaned == key {
            return Ok(idx);
        }
    }
    Err(Error::InvalidArgument(format!(
        "unknown EQ band '{input}' (expected 1..10 or 31.25, 62.5, 125, 250, 500, 1k, 2k, 4k, 8k, 16k)"
    )))
}

/// Parses a strict RepeatMode string (supporting MusicSpin aliases), rejecting unknown values.
pub fn parse_repeat_mode_strict(input: &str) -> Result<RepeatMode> {
    match input.trim().to_ascii_lowercase().as_str() {
        "off" | "none" | "no" => Ok(RepeatMode::Off),
        "one" | "track" | "single" => Ok(RepeatMode::One),
        "all" | "queue" => Ok(RepeatMode::All),
        _ => Err(Error::InvalidArgument(format!(
            "invalid repeat mode '{input}' (expected off, one, or all)"
        ))),
    }
}

/// Parses a strict NormalizationMode string, rejecting unknown values.
pub fn parse_normalization_mode_strict(input: &str) -> Result<NormalizationMode> {
    match input.trim().to_ascii_lowercase().as_str() {
        "off" | "none" | "disabled" => Ok(NormalizationMode::Off),
        "track" => Ok(NormalizationMode::Track),
        "album" => Ok(NormalizationMode::Album),
        "auto" => Ok(NormalizationMode::Auto),
        _ => Err(Error::InvalidArgument(format!(
            "invalid normalization mode '{input}' (expected off, track, album, or auto)"
        ))),
    }
}

/// Parses a CLI/IPC volume argument into a target percentage in `[0.0, 100.0]`.
///
/// Supported forms:
/// - Absolute linear: `0.5`, `1`, `0` (in `0.0..=1.0`)
/// - Absolute percent: `50%`, `100%`, `0%` (in `0..=100`)
/// - Absolute decibels: `-6db`, `-12.5 dB`, `0db` (in `-60..=0`; `-inf`/`-infdb` -> 0%)
/// - Relative linear: `+0.1`, `-0.2`
/// - Relative percent: `+10%`, `-5%`
/// - Relative decibels: `+3db`, `-6db` (relative to current dB; starting from 0% uses -60 dB floor)
pub fn parse_volume_arg(input: &str, current_pct: f64) -> Result<f64> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(Error::InvalidArgument("volume value cannot be empty".into()));
    }
    let lower = trimmed.to_ascii_lowercase();

    // Check dB suffix first
    if let Some(body) = lower.strip_suffix("db") {
        let body = body.trim();
        if body == "-inf" || body == "-infinity" {
            return Ok(0.0);
        }
        let is_rel_plus = body.starts_with('+');
        // Note: negative dB values like "-6db" are ALWAYS absolute in audio UX unless
        // explicitly written with a double sign or we distinguish: Wait — how does MusicSpin handle
        // "-6db" vs "+3db"? Absolute dB is always <= 0 (e.g. -6dB = 50% amplitude), while "+3db" is
        // always a relative boost! Let's treat "+Xdb" as relative boost, and "-Xdb" / "0db" as
        // absolute dB in [-60, 0] (matching audio UI conventions where 0 dB is full scale).
        let num: f64 = body
            .parse()
            .map_err(|_| Error::InvalidArgument(format!("invalid volume '{input}'")))?;
        if !num.is_finite() {
            return Err(Error::InvalidArgument(format!("invalid volume '{input}'")));
        }
        if is_rel_plus {
            let cur_db = if current_pct <= 0.0 {
                MIN_VOLUME_DB
            } else {
                linear_to_db(current_pct / 100.0).max(MIN_VOLUME_DB)
            };
            let target_db = (cur_db + num).clamp(MIN_VOLUME_DB, 0.0);
            let pct = (db_to_linear(target_db) as f64 * 100.0).clamp(0.0, 100.0);
            return Ok(pct);
        }
        if num > 0.0 || num < MIN_VOLUME_DB {
            return Err(Error::InvalidArgument(format!(
                "dB volume '{input}' out of range ({MIN_VOLUME_DB} dB to 0 dB)"
            )));
        }
        if (num - MIN_VOLUME_DB).abs() < 1e-9 {
            return Ok(0.0);
        }
        return Ok((db_to_linear(num) as f64 * 100.0).clamp(0.0, 100.0));
    }

    // Percent suffix
    if let Some(body) = lower.strip_suffix('%') {
        let body = body.trim();
        let is_rel = body.starts_with('+') || body.starts_with('-');
        let num: f64 = body
            .parse()
            .map_err(|_| Error::InvalidArgument(format!("invalid volume '{input}'")))?;
        if !num.is_finite() {
            return Err(Error::InvalidArgument(format!("invalid volume '{input}'")));
        }
        if is_rel {
            return Ok((current_pct + num).clamp(0.0, 100.0));
        }
        if !(0.0..=100.0).contains(&num) {
            return Err(Error::InvalidArgument(format!(
                "percent volume '{input}' out of range (0% to 100%)"
            )));
        }
        return Ok(num);
    }

    // Linear 0.0..=1.0 (or relative +0.1 / -0.1)
    let is_rel = lower.starts_with('+') || lower.starts_with('-');
    let num: f64 = lower
        .parse()
        .map_err(|_| Error::InvalidArgument(format!("invalid volume '{input}'")))?;
    if !num.is_finite() {
        return Err(Error::InvalidArgument(format!("invalid volume '{input}'")));
    }
    if is_rel {
        return Ok((current_pct + num * 100.0).clamp(0.0, 100.0));
    }
    if !(0.0..=1.0).contains(&num) {
        return Err(Error::InvalidArgument(format!(
            "linear volume '{input}' out of range (0.0 to 1.0; use '%' for percentages)"
        )));
    }
    Ok(num * 100.0)
}

/// Resolves CLI/IPC target strings (library track IDs, library track paths, or direct file paths)
/// into `TrackRecord`s.
pub fn resolve_targets(db: &LibraryDb, targets: &[String]) -> Result<Vec<TrackRecord>> {
    let mut resolved = Vec::with_capacity(targets.len());
    for target in targets {
        if let Some(found) = db.find_track(target)? {
            resolved.push(found);
            continue;
        }
        let p = PathBuf::from(target);
        if !p.exists() {
            return Err(Error::NotFound(format!("track or file not found: '{target}'")));
        }
        if p.is_dir() {
            return Err(Error::InvalidArgument(format!(
                "target is a directory, not an audio file: '{target}'"
            )));
        }
        let canonical = std::fs::canonicalize(&p).unwrap_or(p);
        let path_str = canonical.to_string_lossy().to_string();
        let title = canonical
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("Unknown")
            .to_string();
        resolved.push(TrackRecord {
            id: format!("direct:{}", path_key(&path_str)),
            path: path_str.clone(),
            path_key: path_key(&path_str),
            folder_id: String::new(),
            title,
            artist: String::new(),
            album_artist: String::new(),
            album: String::new(),
            album_id: album_key("", ""),
            track_number: None,
            disc_number: None,
            year: None,
            genre: None,
            duration_seconds: 0.0,
            format: canonical
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase(),
            sample_rate: 44_100,
            bits_per_sample: None,
            bitrate_kbps: None,
            channels: 2,
            is_lossless: false,
            is_hi_res: false,
            has_embedded_cover: false,
            replaygain_track_gain: None,
            replaygain_track_peak: None,
            replaygain_album_gain: None,
            replaygain_album_peak: None,
            size_bytes: 0,
            modified_utc: 0,
        });
    }
    Ok(resolved)
}

pub fn build_live_status(ctx: &mut LiveControlContext<'_>) -> LiveStatusPayload {
    let playback = ctx.engine.status();
    let sample_rate = playback
        .stream_format
        .map(|f| f.sample_rate)
        .unwrap_or(48_000);
    let eq = ctx.engine.equalizer();
    let norm = ctx.engine.normalization();
    LiveStatusPayload {
        playback,
        volume_pct: *ctx.volume_pct,
        muted: *ctx.muted,
        volume_in_decibels: ctx.settings.volume_in_decibels,
        equalizer: EqualizerStatusPayload::from_settings(&eq, ctx.settings, sample_rate),
        normalization: norm,
    }
}

fn map_error_response(err: Error) -> IpcResponse {
    let code = match &err {
        Error::InvalidArgument(_) => "invalid_argument",
        Error::NotFound(_) => "not_found",
        Error::Audio(_) => "audio_error",
        Error::Db(_) => "db_error",
        Error::Io(_) => "io_error",
        Error::Json(_) => "json_error",
    };
    IpcResponse::err(code, err.to_string())
}

/// Executes a single `IpcCommand` against a live player context (`PlaybackEngine`, `LibraryDb`,
/// `AppSettings`, volume/mute state), returning the JSON response and mutation flags.
pub fn dispatch_ipc_command(
    command: IpcCommand,
    ctx: &mut LiveControlContext<'_>,
) -> (IpcResponse, LiveMutation) {
    let queue_path = ctx.settings_path.with_file_name("queue.json");
    let save_queue = |engine: &mut PlaybackEngine| {
        let _ = PersistedQueue::from_engine(engine).save(&queue_path);
    };
    let mut m = LiveMutation::default();
    match command {
        IpcCommand::Ping => (
            IpcResponse::ok(json!({
                "pong": true,
                "pid": std::process::id(),
                "version": env!("CARGO_PKG_VERSION"),
            })),
            m,
        ),
        IpcCommand::Status => {
            let status = build_live_status(ctx);
            (IpcResponse::ok_serializable(&status), m)
        }
        IpcCommand::Queue => {
            let st = ctx.engine.status();
            let visible = ctx.engine.visible_queue();
            let items: Vec<QueueItemPayload> = visible
                .into_iter()
                .enumerate()
                .map(|(i, (track, is_radio_pick))| {
                    let current = if st.is_radio {
                        i == 0 && st.current_index.is_some()
                    } else {
                        st.current_index == Some(i)
                    };
                    QueueItemPayload {
                        index: i,
                        position: i + 1,
                        current,
                        is_radio_pick,
                        track_id: track.id,
                        title: track.title,
                        artist: track.artist,
                        album: track.album,
                        duration_seconds: track.duration_seconds,
                        path: track.path,
                    }
                })
                .collect();
            let payload = QueueListPayload {
                current_index: st.current_index,
                count: items.len(),
                is_radio: st.is_radio,
                items,
            };
            (IpcResponse::ok_serializable(&payload), m)
        }
        IpcCommand::Play {
            targets,
            shuffle,
            start_index,
        } => {
            if targets.is_empty() {
                if let Err(e) = ctx.engine.play() {
                    return (map_error_response(e), m);
                }
                m.playback = true;
                let status = build_live_status(ctx);
                return (IpcResponse::ok_serializable(&status), m);
            }
            let tracks = match resolve_targets(ctx.db, &targets) {
                Ok(t) => t,
                Err(e) => return (map_error_response(e), m),
            };
            if shuffle {
                ctx.engine.set_shuffle(true);
                ctx.settings.shuffle = true;
                let _ = ctx.settings.save(ctx.settings_path);
                m.settings = true;
            }
            let idx = start_index.min(tracks.len().saturating_sub(1));
            if let Err(e) = ctx.engine.load_queue(tracks, idx, true) {
                return (map_error_response(e), m);
            }
            save_queue(ctx.engine);
            m.playback = true;
            let status = build_live_status(ctx);
            (IpcResponse::ok_serializable(&status), m)
        }
        IpcCommand::QueueAdd { targets, play_next } => {
            if targets.is_empty() {
                return (
                    IpcResponse::err("invalid_argument", "queue_add requires at least one target"),
                    m,
                );
            }
            let tracks = match resolve_targets(ctx.db, &targets) {
                Ok(t) => t,
                Err(e) => return (map_error_response(e), m),
            };
            let res = if play_next {
                ctx.engine.insert_tracks_next(tracks)
            } else {
                ctx.engine.append_tracks(tracks)
            };
            if let Err(e) = res {
                return (map_error_response(e), m);
            }
            save_queue(ctx.engine);
            m.playback = true;
            let status = build_live_status(ctx);
            (IpcResponse::ok_serializable(&status), m)
        }
        IpcCommand::QueueRemove { index } => {
            if let Err(e) = ctx.engine.remove_queue_index(index) {
                return (map_error_response(e), m);
            }
            save_queue(ctx.engine);
            m.playback = true;
            let status = build_live_status(ctx);
            (IpcResponse::ok_serializable(&status), m)
        }
        IpcCommand::QueueMove { from, to } => {
            if let Err(e) = ctx.engine.move_queue_index(from, to) {
                return (map_error_response(e), m);
            }
            save_queue(ctx.engine);
            m.playback = true;
            let status = build_live_status(ctx);
            (IpcResponse::ok_serializable(&status), m)
        }
        IpcCommand::QueueClear => {
            ctx.engine.clear_queue();
            save_queue(ctx.engine);
            m.playback = true;
            let status = build_live_status(ctx);
            (IpcResponse::ok_serializable(&status), m)
        }
        IpcCommand::QueueSelect { index, auto_play } => {
            if let Err(e) = ctx.engine.select_index(index, auto_play) {
                return (map_error_response(e), m);
            }
            save_queue(ctx.engine);
            m.playback = true;
            let status = build_live_status(ctx);
            (IpcResponse::ok_serializable(&status), m)
        }
        IpcCommand::Pause => {
            if let Err(e) = ctx.engine.pause() {
                return (map_error_response(e), m);
            }
            save_queue(ctx.engine);
            m.playback = true;
            let status = build_live_status(ctx);
            (IpcResponse::ok_serializable(&status), m)
        }
        IpcCommand::Resume => {
            if let Err(e) = ctx.engine.play() {
                return (map_error_response(e), m);
            }
            save_queue(ctx.engine);
            m.playback = true;
            let status = build_live_status(ctx);
            (IpcResponse::ok_serializable(&status), m)
        }
        IpcCommand::Toggle => {
            if let Err(e) = ctx.engine.toggle_play() {
                return (map_error_response(e), m);
            }
            save_queue(ctx.engine);
            m.playback = true;
            let status = build_live_status(ctx);
            (IpcResponse::ok_serializable(&status), m)
        }
        IpcCommand::Stop => {
            ctx.engine.stop();
            save_queue(ctx.engine);
            m.playback = true;
            let status = build_live_status(ctx);
            (IpcResponse::ok_serializable(&status), m)
        }
        IpcCommand::Next => {
            if let Err(e) = ctx.engine.next() {
                return (map_error_response(e), m);
            }
            save_queue(ctx.engine);
            m.playback = true;
            let status = build_live_status(ctx);
            (IpcResponse::ok_serializable(&status), m)
        }
        IpcCommand::Prev => {
            if let Err(e) = ctx.engine.prev() {
                return (map_error_response(e), m);
            }
            save_queue(ctx.engine);
            m.playback = true;
            let status = build_live_status(ctx);
            (IpcResponse::ok_serializable(&status), m)
        }
        IpcCommand::Seek { target } => {
            if let Err(e) = ctx.engine.seek_syntax(&target) {
                return (map_error_response(e), m);
            }
            save_queue(ctx.engine);
            m.playback = true;
            let status = build_live_status(ctx);
            (IpcResponse::ok_serializable(&status), m)
        }
        IpcCommand::Volume { value } => {
            if let Some(expr) = value {
                let pct = match parse_volume_arg(&expr, *ctx.volume_pct) {
                    Ok(v) => v,
                    Err(e) => return (map_error_response(e), m),
                };
                *ctx.volume_pct = pct;
                if pct > 0.0 {
                    *ctx.muted = false;
                }
                let linear = if *ctx.muted {
                    0.0
                } else {
                    (pct / 100.0).clamp(0.0, 1.0) as f32
                };
                ctx.engine.set_volume(linear);
                ctx.settings.volume = (pct / 100.0).clamp(0.0, 1.0);
                ctx.settings.muted = *ctx.muted;
                let _ = ctx.settings.save(ctx.settings_path);
                m.volume = true;
                m.settings = true;
            }
            let status = build_live_status(ctx);
            (IpcResponse::ok_serializable(&status), m)
        }
        IpcCommand::Mute { muted } => {
            let next_muted = muted.unwrap_or(!*ctx.muted);
            *ctx.muted = next_muted;
            let linear = if next_muted {
                0.0
            } else {
                (*ctx.volume_pct / 100.0).clamp(0.0, 1.0) as f32
            };
            ctx.engine.set_volume(linear);
            ctx.settings.muted = next_muted;
            let _ = ctx.settings.save(ctx.settings_path);
            m.volume = true;
            m.settings = true;
            let status = build_live_status(ctx);
            (IpcResponse::ok_serializable(&status), m)
        }
        IpcCommand::Repeat { mode } => {
            if let Some(raw) = mode {
                let parsed = match parse_repeat_mode_strict(&raw) {
                    Ok(r) => r,
                    Err(e) => return (map_error_response(e), m),
                };
                ctx.engine.set_repeat(parsed);
                ctx.settings.repeat = parsed.as_str().to_string();
                let _ = ctx.settings.save(ctx.settings_path);
                m.settings = true;
                m.playback = true;
            }
            let status = build_live_status(ctx);
            (IpcResponse::ok_serializable(&status), m)
        }
        IpcCommand::Shuffle { enabled } => {
            let current = ctx.engine.status().shuffle;
            let next_shuffle = enabled.unwrap_or(!current);
            ctx.engine.set_shuffle(next_shuffle);
            ctx.settings.shuffle = next_shuffle;
            let _ = ctx.settings.save(ctx.settings_path);
            m.settings = true;
            m.playback = true;
            let status = build_live_status(ctx);
            (IpcResponse::ok_serializable(&status), m)
        }
        IpcCommand::Normalize {
            mode,
            target_lufs,
            preamp_db,
        } => {
            let mut norm = ctx.engine.normalization();
            let mut changed = false;
            if let Some(raw_mode) = mode {
                match parse_normalization_mode_strict(&raw_mode) {
                    Ok(parsed) => {
                        norm.mode = parsed;
                        changed = true;
                    }
                    Err(e) => return (map_error_response(e), m),
                }
            }
            if let Some(lufs) = target_lufs {
                if !lufs.is_finite() || !(MIN_TARGET_LUFS..=MAX_TARGET_LUFS).contains(&lufs) {
                    return (
                        IpcResponse::err(
                            "invalid_argument",
                            format!(
                                "target_lufs must be between {MIN_TARGET_LUFS} and {MAX_TARGET_LUFS}"
                            ),
                        ),
                        m,
                    );
                }
                norm.target_lufs = lufs;
                changed = true;
            }
            if let Some(preamp) = preamp_db {
                if !preamp.is_finite() || !(NORM_MIN_PREAMP_DB..=NORM_MAX_PREAMP_DB).contains(&preamp)
                {
                    return (
                        IpcResponse::err(
                            "invalid_argument",
                            format!(
                                "preamp_db must be between {NORM_MIN_PREAMP_DB} and {NORM_MAX_PREAMP_DB}"
                            ),
                        ),
                        m,
                    );
                }
                norm.preamp_db = preamp;
                changed = true;
            }
            if changed {
                let norm = norm.clamped();
                ctx.engine.set_normalization(norm.clone());
                ctx.settings.normalization = norm.mode.as_str().to_string();
                ctx.settings.normalization_target_lufs = norm.target_lufs;
                ctx.settings.normalization_preamp_db = norm.preamp_db;
                let _ = ctx.settings.save(ctx.settings_path);
                m.settings = true;
            }
            let status = build_live_status(ctx);
            (IpcResponse::ok_serializable(&status), m)
        }
        IpcCommand::Eq { action } => {
            let mut eq = ctx.engine.equalizer();
            let mut changed = false;
            match action {
                EqIpcAction::Show => {}
                EqIpcAction::On => {
                    eq.enabled = true;
                    changed = true;
                }
                EqIpcAction::Off => {
                    eq.enabled = false;
                    changed = true;
                }
                EqIpcAction::SetBand { band, db } => {
                    let idx = match parse_eq_band(&band) {
                        Ok(i) => i,
                        Err(e) => return (map_error_response(e), m),
                    };
                    if !db.is_finite() || !(MIN_GAIN_DB..=MAX_GAIN_DB).contains(&db) {
                        return (
                            IpcResponse::err(
                                "invalid_argument",
                                format!("EQ band gain must be between {MIN_GAIN_DB} and {MAX_GAIN_DB} dB"),
                            ),
                            m,
                        );
                    }
                    eq.gains[idx] = db;
                    eq.enabled = true;
                    eq.preset = matching_builtin_preset(&eq.gains).map(|p| p.id.to_string());
                    changed = true;
                }
                EqIpcAction::Preamp { db } => {
                    if !db.is_finite() || !(EQ_MIN_PREAMP_DB..=EQ_MAX_PREAMP_DB).contains(&db) {
                        return (
                            IpcResponse::err(
                                "invalid_argument",
                                format!(
                                    "EQ preamp must be between {EQ_MIN_PREAMP_DB} and {EQ_MAX_PREAMP_DB} dB"
                                ),
                            ),
                            m,
                        );
                    }
                    eq.preamp_db = db;
                    changed = true;
                }
                EqIpcAction::Preset { name } => {
                    let Some((resolved_id, gains)) = find_any_preset(ctx.settings, &name) else {
                        let names: Vec<&str> = BUILTIN_PRESETS.iter().map(|p| p.id).collect();
                        return (
                            IpcResponse::err(
                                "invalid_argument",
                                format!(
                                    "unknown EQ preset '{name}' (built-in: {})",
                                    names.join(", ")
                                ),
                            ),
                            m,
                        );
                    };
                    eq.gains = gains;
                    eq.preset = Some(resolved_id);
                    eq.enabled = true;
                    changed = true;
                }
                EqIpcAction::SavePreset { name } => {
                    match save_user_preset(ctx.settings, &name, &eq.gains) {
                        Ok(key) => {
                            eq.preset = Some(key);
                            changed = true;
                        }
                        Err(e) => return (map_error_response(e), m),
                    }
                }
                EqIpcAction::DeletePreset { name } => {
                    match delete_user_preset(ctx.settings, &name) {
                        Ok(true) => {
                            let norm = crate::audio::equalizer::normalize_preset_name(&name);
                            if eq.preset.as_deref() == Some(norm.as_str()) {
                                eq.preset = None;
                            }
                            changed = true;
                        }
                        Ok(false) => {
                            return (
                                IpcResponse::err(
                                    "not_found",
                                    format!("user EQ preset '{name}' not found"),
                                ),
                                m,
                            );
                        }
                        Err(e) => return (map_error_response(e), m),
                    }
                }
                EqIpcAction::Flat => {
                    eq.gains = [0.0; BAND_COUNT];
                    eq.preamp_db = 0.0;
                    eq.preset = Some("flat".to_string());
                    changed = true;
                }
            }
            if changed {
                let eq = eq.clamped();
                ctx.engine.set_equalizer(eq.clone());
                eq.apply_to_app_settings(ctx.settings);
                let _ = ctx.settings.save(ctx.settings_path);
                m.equalizer = true;
                m.settings = true;
            }
            let status = build_live_status(ctx);
            (IpcResponse::ok_serializable(&status.equalizer), m)
        }
        IpcCommand::RadioStart { filter } => {
            let pool = match ctx.db.radio_pool(&filter) {
                Ok(p) => p,
                Err(e) => return (map_error_response(e), m),
            };
            let favorites = ctx.db.list_favorite_ids().unwrap_or_default();
            if let Err(e) = ctx.engine.start_radio(pool, filter, favorites, true) {
                return (map_error_response(e), m);
            }
            m.playback = true;
            let status = build_live_status(ctx);
            (IpcResponse::ok_serializable(&status), m)
        }
        IpcCommand::RadioEnd => {
            ctx.engine.end_radio();
            m.playback = true;
            let status = build_live_status(ctx);
            (IpcResponse::ok_serializable(&status), m)
        }
        IpcCommand::LibraryScan => match ctx.db.scan_all_folders() {
            Ok(report) => {
                m.library = true;
                (IpcResponse::ok_serializable(&report), m)
            }
            Err(e) => (map_error_response(e), m),
        },
        IpcCommand::Quit => {
            save_queue(ctx.engine);
            ctx.engine.stop();
            m.playback = true;
            m.quit = true;
            (IpcResponse::ok(json!({ "quitting": true })), m)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::sync::Mutex;

    use super::*;
    use crate::audio::output::NullAudioProvider;

    fn write_wav(path: &Path, sample_rate: u32, seconds: f64) {
        let channels: u16 = 2;
        let bits: u16 = 16;
        let frames = (sample_rate as f64 * seconds) as u32;
        let bps = (bits / 8) as u32;
        let data_size = frames * channels as u32 * bps;
        let mut buf = Vec::with_capacity((44 + data_size) as usize);
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&(36 + data_size).to_le_bytes());
        buf.extend_from_slice(b"WAVEfmt ");
        buf.extend_from_slice(&16u32.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.extend_from_slice(&channels.to_le_bytes());
        buf.extend_from_slice(&sample_rate.to_le_bytes());
        buf.extend_from_slice(&(sample_rate * channels as u32 * bps).to_le_bytes());
        buf.extend_from_slice(&(channels * (bits / 8)).to_le_bytes());
        buf.extend_from_slice(&bits.to_le_bytes());
        buf.extend_from_slice(b"data");
        buf.extend_from_slice(&data_size.to_le_bytes());
        buf.resize((44 + data_size) as usize, 0u8);
        std::fs::write(path, buf).unwrap();
    }

    #[test]
    fn parse_volume_and_eq_band_cover_happy_edge_and_unhappy_inputs() {
        // Linear absolute & relative
        assert!((parse_volume_arg("0.5", 100.0).unwrap() - 50.0).abs() < 1e-6);
        assert!((parse_volume_arg("1", 20.0).unwrap() - 100.0).abs() < 1e-6);
        assert!((parse_volume_arg("0", 80.0).unwrap() - 0.0).abs() < 1e-6);
        assert!((parse_volume_arg("+0.15", 50.0).unwrap() - 65.0).abs() < 1e-6);
        assert!((parse_volume_arg("-0.9", 50.0).unwrap() - 0.0).abs() < 1e-6);

        // Percent absolute & relative
        assert!((parse_volume_arg("75%", 10.0).unwrap() - 75.0).abs() < 1e-6);
        assert!((parse_volume_arg("+30%", 85.0).unwrap() - 100.0).abs() < 1e-6);
        assert!((parse_volume_arg("-25%", 10.0).unwrap() - 0.0).abs() < 1e-6);

        // Decibels absolute & relative
        assert!((parse_volume_arg("0db", 20.0).unwrap() - 100.0).abs() < 1e-6);
        assert!((parse_volume_arg("-6db", 100.0).unwrap() - 50.1187).abs() < 0.05);
        assert!((parse_volume_arg("-60db", 100.0).unwrap() - 0.0).abs() < 1e-6);
        assert!((parse_volume_arg("-infdb", 100.0).unwrap() - 0.0).abs() < 1e-6);
        let boosted = parse_volume_arg("+6db", 50.1187).unwrap();
        assert!((boosted - 100.0).abs() < 0.1, "got {boosted}");

        // Unhappy volume inputs
        for bad in ["", "  ", "1.5", "150%", "6db", "-70db", "NaN", "loud", "50%%"] {
            assert!(parse_volume_arg(bad, 50.0).is_err(), "expected err for '{bad}'");
        }

        // EQ band parsing
        assert_eq!(parse_eq_band("1").unwrap(), 0);
        assert_eq!(parse_eq_band("10").unwrap(), 9);
        assert_eq!(parse_eq_band("31.25Hz").unwrap(), 0);
        assert_eq!(parse_eq_band("62.5").unwrap(), 1);
        assert_eq!(parse_eq_band("1k").unwrap(), 5);
        assert_eq!(parse_eq_band("1KHz").unwrap(), 5);
        assert_eq!(parse_eq_band("16000").unwrap(), 9);
        for bad in ["", "0", "11", "999", "bass", "-1"] {
            assert!(parse_eq_band(bad).is_err(), "expected err for '{bad}'");
        }

        // Strict repeat & normalization parsing
        assert_eq!(parse_repeat_mode_strict("track").unwrap(), RepeatMode::One);
        assert_eq!(parse_repeat_mode_strict("queue").unwrap(), RepeatMode::All);
        assert_eq!(parse_repeat_mode_strict("none").unwrap(), RepeatMode::Off);
        assert!(parse_repeat_mode_strict("forever").is_err());
        assert_eq!(
            parse_normalization_mode_strict("AUTO").unwrap(),
            NormalizationMode::Auto
        );
        assert!(parse_normalization_mode_strict("loud").is_err());
    }

    #[test]
    fn ipc_server_enforces_auth_handles_malformed_json_and_cleans_up_safely() {
        let tmp = tempfile::tempdir().unwrap();
        let ep_path = tmp.path().join("ipc.json");

        let server = IpcServer::start_with_handler(ep_path.clone(), |cmd| match cmd {
            IpcCommand::Ping => IpcResponse::ok(json!({ "pong": true })),
            _ => IpcResponse::err("unsupported", "unsupported"),
        })
        .unwrap();

        assert!(ep_path.exists());
        assert!(IpcClient::probe(&ep_path).is_some());

        // 1. Valid authenticated ping succeeds
        let resp = IpcClient::send(&ep_path, IpcCommand::Ping).unwrap();
        assert!(resp.ok);
        assert_eq!(resp.data.unwrap()["pong"], true);

        // 2. Wrong token is rejected with "unauthorized"
        let mut forged = server.endpoint().clone();
        forged.token = "0".repeat(64);
        let unauth = IpcClient::send_to_endpoint(&forged, IpcCommand::Ping).unwrap();
        assert!(!unauth.ok);
        assert_eq!(unauth.error_code.as_deref(), Some("unauthorized"));

        // 3. Raw malformed JSON returns "invalid_json" without crashing server
        {
            let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, server.endpoint().port));
            let mut stream = TcpStream::connect(addr).unwrap();
            stream.write_all(b"{not valid json\n").unwrap();
            stream.flush().unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let parsed: IpcResponse = serde_json::from_str(&line).unwrap();
            assert!(!parsed.ok);
            assert_eq!(parsed.error_code.as_deref(), Some("invalid_json"));
        }

        // 4. Server still healthy after malformed request
        let resp2 = IpcClient::send(&ep_path, IpcCommand::Ping).unwrap();
        assert!(resp2.ok);

        // 5. Overwriting ipc.json with a newer server prevents the old server's Drop from deleting it
        let server2 = IpcServer::start_with_handler(ep_path.clone(), |_| {
            IpcResponse::ok(json!({ "pong": true, "server": 2 }))
        })
        .unwrap();
        drop(server);
        assert!(ep_path.exists(), "dropping old server must not delete newer ipc.json");
        let resp3 = IpcClient::send(&ep_path, IpcCommand::Ping).unwrap();
        assert_eq!(resp3.data.unwrap()["server"], 2);

        // 6. Dropping the active server deletes ipc.json cleanly
        drop(server2);
        assert!(!ep_path.exists());
        assert!(IpcClient::probe(&ep_path).is_none());
        assert!(IpcClient::send(&ep_path, IpcCommand::Ping).is_err());

        // 7. Stale ipc.json pointing to an unbound port is treated as not running
        let stale = IpcEndpoint {
            pid: 999_999,
            port: 1,
            token: "dead".into(),
            version: "0.1.0".into(),
            started_at: Utc::now().to_rfc3339(),
        };
        stale.save_atomic(&ep_path).unwrap();
        assert!(IpcClient::probe(&ep_path).is_none());
        assert!(IpcClient::send(&ep_path, IpcCommand::Ping).is_err());
    }

    #[test]
    fn ipc_end_to_end_controls_live_engine_eq_normalization_volume_and_radio() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let music_dir = tmp.path().join("music").join("Daft Punk").join("Discovery");
        std::fs::create_dir_all(&music_dir).unwrap();
        let wav1 = music_dir.join("01 One More Time.wav");
        let wav2 = music_dir.join("02 Aerodynamic.wav");
        write_wav(&wav1, 44_100, 1.5);
        write_wav(&wav2, 44_100, 1.5);

        let ep_path = data_dir.join("ipc.json");
        let settings_path = data_dir.join("settings.json");
        let db_path = data_dir.join("library.db");
        {
            let db = LibraryDb::open(&db_path).unwrap();
            db.add_folder(&music_dir).unwrap();
            db.scan_all_folders().unwrap();
        }

        struct SharedHost {
            engine: PlaybackEngine,
            db: LibraryDb,
            settings: AppSettings,
            settings_path: PathBuf,
            volume_pct: f64,
            muted: bool,
        }

        let host = Arc::new(Mutex::new(SharedHost {
            engine: PlaybackEngine::new(Arc::new(NullAudioProvider)),
            db: LibraryDb::open(&db_path).unwrap(),
            settings: AppSettings::default(),
            settings_path: settings_path.clone(),
            volume_pct: 100.0,
            muted: false,
        }));

        let host_c = Arc::clone(&host);
        let _server = IpcServer::start_with_handler(ep_path.clone(), move |cmd| {
            let mut h = host_c.lock().unwrap();
            let SharedHost {
                engine,
                db,
                settings,
                settings_path,
                volume_pct,
                muted,
            } = &mut *h;
            let mut ctx = LiveControlContext {
                engine,
                db,
                settings,
                settings_path,
                volume_pct,
                muted,
            };
            dispatch_ipc_command(cmd, &mut ctx).0
        })
        .unwrap();

        // Play two tracks by path
        let r = IpcClient::send(
            &ep_path,
            IpcCommand::Play {
                targets: vec![
                    wav1.to_string_lossy().to_string(),
                    wav2.to_string_lossy().to_string(),
                ],
                shuffle: false,
                start_index: 0,
            },
        )
        .unwrap();
        assert!(r.ok, "{:?}", r.error);
        let st = r.data.unwrap();
        assert_eq!(st["playback"]["state"], "playing");
        assert_eq!(st["playback"]["queue_count"], 2);

        // Queue list reflects both entries
        let q = IpcClient::send(&ep_path, IpcCommand::Queue).unwrap();
        assert!(q.ok);
        assert_eq!(q.data.unwrap()["count"], 2);

        // Pause -> Resume -> Seek -> Next -> Prev
        let r = IpcClient::send(&ep_path, IpcCommand::Pause).unwrap();
        assert_eq!(r.data.unwrap()["playback"]["state"], "paused");
        let r = IpcClient::send(&ep_path, IpcCommand::Seek { target: "0.5".into() }).unwrap();
        assert!(r.ok);
        let pos = r.data.unwrap()["playback"]["position_seconds"].as_f64().unwrap();
        assert!((pos - 0.5).abs() < 0.15, "pos={pos}");
        let r = IpcClient::send(&ep_path, IpcCommand::Next).unwrap();
        assert_eq!(r.data.unwrap()["playback"]["current_index"], 1);
        let r = IpcClient::send(&ep_path, IpcCommand::Prev).unwrap();
        assert_eq!(r.data.unwrap()["playback"]["current_index"], 0);

        // Volume, Mute, Repeat, Shuffle
        let r = IpcClient::send(&ep_path, IpcCommand::Volume { value: Some("50%".into()) }).unwrap();
        assert!((r.data.unwrap()["volume_pct"].as_f64().unwrap() - 50.0).abs() < 1e-6);
        let r = IpcClient::send(&ep_path, IpcCommand::Mute { muted: Some(true) }).unwrap();
        assert_eq!(r.data.unwrap()["muted"], true);
        let r = IpcClient::send(&ep_path, IpcCommand::Repeat { mode: Some("all".into()) }).unwrap();
        assert_eq!(r.data.unwrap()["playback"]["repeat"], "all");
        let r = IpcClient::send(&ep_path, IpcCommand::Shuffle { enabled: Some(true) }).unwrap();
        assert_eq!(r.data.unwrap()["playback"]["shuffle"], true);

        // Normalization & Equalizer
        let r = IpcClient::send(
            &ep_path,
            IpcCommand::Normalize {
                mode: Some("auto".into()),
                target_lufs: Some(-16.0),
                preamp_db: Some(1.5),
            },
        )
        .unwrap();
        assert!(r.ok);
        let norm_val = r.data.unwrap()["normalization"].clone();
        assert_eq!(norm_val["mode"], "auto");
        assert_eq!(norm_val["target_lufs"], -16.0);
        assert_eq!(norm_val["preamp_db"], 1.5);

        let r = IpcClient::send(
            &ep_path,
            IpcCommand::Eq {
                action: EqIpcAction::Preset {
                    name: "Bass Boost".into(),
                },
            },
        )
        .unwrap();
        assert!(r.ok);
        let eq_val = r.data.unwrap();
        assert_eq!(eq_val["enabled"], true);
        assert_eq!(eq_val["preset"], "bass-boost");

        let r = IpcClient::send(
            &ep_path,
            IpcCommand::Eq {
                action: EqIpcAction::SetBand {
                    band: "1k".into(),
                    db: -3.5,
                },
            },
        )
        .unwrap();
        assert!(r.ok);
        assert_eq!(r.data.unwrap()["gains"][5], -3.5);

        // Radio start & end
        let r = IpcClient::send(
            &ep_path,
            IpcCommand::RadioStart {
                filter: RadioFilter::default(),
            },
        )
        .unwrap();
        assert!(r.ok, "{:?}", r.error);
        assert_eq!(r.data.unwrap()["playback"]["is_radio"], true);
        let r = IpcClient::send(&ep_path, IpcCommand::RadioEnd).unwrap();
        assert_eq!(r.data.unwrap()["playback"]["is_radio"], false);

        // Settings persisted to disk
        let saved = AppSettings::load(&settings_path).unwrap();
        assert_eq!(saved.repeat, "all");
        assert!(saved.shuffle);
        assert!(saved.muted);
        assert_eq!(saved.normalization, "auto");
        assert_eq!(saved.normalization_target_lufs, -16.0);
        assert!(saved.equalizer_enabled);

        // Invalid inputs return structured error codes
        let bad = IpcClient::send(
            &ep_path,
            IpcCommand::Eq {
                action: EqIpcAction::SetBand {
                    band: "99".into(),
                    db: 0.0,
                },
            },
        )
        .unwrap();
        assert!(!bad.ok);
        assert_eq!(bad.error_code.as_deref(), Some("invalid_argument"));

        // Quit stops playback
        let q = IpcClient::send(&ep_path, IpcCommand::Quit).unwrap();
        assert!(q.ok);
        assert_eq!(q.data.unwrap()["quitting"], true);
    }

    #[test]
    fn capture_and_takeover_snapshots_queue_position_and_stops_previous_player() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let wav1 = tmp.path().join("track1.wav");
        let wav2 = tmp.path().join("track2.wav");
        write_wav(&wav1, 44_100, 1.5);
        write_wav(&wav2, 44_100, 1.5);

        let ep_path = data_dir.join("ipc.json");
        let settings_path = data_dir.join("settings.json");
        let db_path = data_dir.join("library.db");

        struct Host {
            engine: PlaybackEngine,
            db: LibraryDb,
            settings: AppSettings,
            settings_path: PathBuf,
            volume_pct: f64,
            muted: bool,
            quit_called: bool,
        }

        let host = Arc::new(Mutex::new(Host {
            engine: PlaybackEngine::new(Arc::new(NullAudioProvider)),
            db: LibraryDb::open(&db_path).unwrap(),
            settings: AppSettings::default(),
            settings_path,
            volume_pct: 100.0,
            muted: false,
            quit_called: false,
        }));

        // Start a fake "different PID" endpoint by spawning an IpcServer and rewriting pid in ipc.json
        let host_c = Arc::clone(&host);
        let server = IpcServer::start_with_handler(ep_path.clone(), move |cmd| {
            let mut h = host_c.lock().unwrap();
            let Host {
                engine,
                db,
                settings,
                settings_path,
                volume_pct,
                muted,
                quit_called,
            } = &mut *h;
            let mut ctx = LiveControlContext {
                engine,
                db,
                settings,
                settings_path,
                volume_pct,
                muted,
            };
            let (resp, m) = dispatch_ipc_command(cmd, &mut ctx);
            if m.quit {
                *quit_called = true;
            }
            resp
        })
        .unwrap();

        // Simulate a separate process PID so takeover doesn't skip self-PID
        let mut fake_ep = server.endpoint().clone();
        fake_ep.pid = std::process::id().wrapping_add(1);
        fake_ep.save_atomic(&ep_path).unwrap();

        // Start playback at 50% volume on track 2
        IpcClient::send(
            &ep_path,
            IpcCommand::Volume {
                value: Some("50%".into()),
            },
        )
        .unwrap();
        IpcClient::send(
            &ep_path,
            IpcCommand::Play {
                targets: vec![
                    wav1.to_string_lossy().to_string(),
                    wav2.to_string_lossy().to_string(),
                ],
                shuffle: false,
                start_index: 1,
            },
        )
        .unwrap();
        IpcClient::send(
            &ep_path,
            IpcCommand::Seek {
                target: "0.4".into(),
            },
        )
        .unwrap();

        let snap = capture_and_takeover_running_player(&ep_path)
            .expect("handover should capture running player");
        assert_eq!(snap.queue.count, 2);
        assert_eq!(snap.status.playback.current_index, Some(1));
        assert_eq!(snap.status.playback.state, crate::playback::PlaybackState::Playing);
        assert!((snap.status.volume_pct - 50.0).abs() < 1e-6);
        assert!(
            snap.status.playback.position_seconds >= 0.3,
            "got {}",
            snap.status.playback.position_seconds
        );
        assert!(host.lock().unwrap().quit_called, "previous player must receive Quit");
        drop(server);
    }

    #[test]
    fn ipc_server_bounds_worker_threads_and_rejects_excess_connections() {
        use std::sync::atomic::AtomicUsize;

        let tmp = tempfile::tempdir().unwrap();
        let ep_path = tmp.path().join("ipc.json");

        let max_workers = 2;
        let max_queued = 1;
        let active = Arc::new(AtomicUsize::new(0));
        let max_seen = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new((Mutex::new(false), Condvar::new()));

        let active_c = Arc::clone(&active);
        let max_seen_c = Arc::clone(&max_seen);
        let gate_c = Arc::clone(&gate);

        let server = IpcServer::start_with_handler_and_limits(
            ep_path.clone(),
            max_workers,
            max_queued,
            move |_cmd| {
                let cur = active_c.fetch_add(1, Ordering::SeqCst) + 1;
                max_seen_c.fetch_max(cur, Ordering::SeqCst);

                let (lock, cvar) = &*gate_c;
                let mut open = lock.lock().unwrap();
                while !*open {
                    open = cvar.wait(open).unwrap();
                }
                drop(open);

                active_c.fetch_sub(1, Ordering::SeqCst);
                IpcResponse::ok(json!({ "ok": true }))
            },
        )
        .unwrap();

        let ep = server.endpoint().clone();
        let pool_ref = Arc::clone(&server.pool);

        // Zero workers spawned before the first connection arrives.
        assert_eq!(pool_ref.spawned_workers(), 0);

        // Occupy both workers with blocked authenticated requests.
        let mut occupied_handles = Vec::new();
        for _ in 0..max_workers {
            let ep_c = ep.clone();
            occupied_handles.push(thread::spawn(move || {
                IpcClient::send_to_endpoint(&ep_c, IpcCommand::Ping).unwrap()
            }));
        }

        // Wait until both workers are actively inside the handler.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while active.load(Ordering::SeqCst) < max_workers {
            assert!(
                std::time::Instant::now() < deadline,
                "workers did not become active in time"
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(pool_ref.spawned_workers(), max_workers);

        // Fill the single pending queue slot with one more authenticated request.
        let ep_queued = ep.clone();
        let queued_handle = thread::spawn(move || {
            IpcClient::send_to_endpoint(&ep_queued, IpcCommand::Ping).unwrap()
        });
        let queue_deadline = std::time::Instant::now() + Duration::from_secs(2);
        while pool_ref.queue.lock().unwrap().pending.len() < max_queued {
            assert!(
                std::time::Instant::now() < queue_deadline,
                "queued request did not enter pending queue in time"
            );
            thread::sleep(Duration::from_millis(5));
        }

        // Excess connections beyond max_workers + max_queued must be rejected immediately as busy
        // without spawning additional worker threads.
        {
            let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, ep.port));
            let stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT).unwrap();
            let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let parsed: IpcResponse = serde_json::from_str(&line).unwrap();
            assert!(!parsed.ok);
            assert_eq!(parsed.error_code.as_deref(), Some("server_busy"));
        }
        for _ in 0..5 {
            match IpcClient::send_to_endpoint(&ep, IpcCommand::Ping) {
                Ok(resp) => {
                    assert!(!resp.ok);
                    assert_eq!(resp.error_code.as_deref(), Some("server_busy"));
                }
                Err(Error::Io(_)) => {
                    // On loopback, closing an overloaded socket before the client's write arrives
                    // can surface as an immediate reset/abort instead of reading the busy banner.
                }
                Err(other) => panic!("unexpected error on busy server: {other:?}"),
            }
        }
        assert_eq!(pool_ref.spawned_workers(), max_workers);

        // Release the gate and confirm all in-flight + queued requests complete cleanly.
        {
            let (lock, cvar) = &*gate;
            *lock.lock().unwrap() = true;
            cvar.notify_all();
        }
        for h in occupied_handles {
            assert!(h.join().unwrap().ok);
        }
        assert!(queued_handle.join().unwrap().ok);

        // A burst of subsequent requests reuses the existing bounded worker pool.
        let mut burst = Vec::new();
        for _ in 0..20 {
            let ep_c = ep.clone();
            burst.push(thread::spawn(move || {
                IpcClient::send_to_endpoint(&ep_c, IpcCommand::Ping)
            }));
        }
        let mut succeeded = 0usize;
        for h in burst {
            if let Ok(resp) = h.join().unwrap() {
                if resp.ok {
                    succeeded += 1;
                } else {
                    assert_eq!(resp.error_code.as_deref(), Some("server_busy"));
                }
            }
        }
        assert!(succeeded > 0);
        assert!(max_seen.load(Ordering::SeqCst) <= max_workers);
        assert!(pool_ref.spawned_workers() <= max_workers);

        // Dropping the server closes the pool and lets all idle workers exit.
        drop(server);
        let exit_deadline = std::time::Instant::now() + Duration::from_secs(2);
        while pool_ref.spawned_workers() > 0 {
            assert!(
                std::time::Instant::now() < exit_deadline,
                "idle workers did not exit on server drop"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }
}
