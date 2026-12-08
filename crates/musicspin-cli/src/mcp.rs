use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use musicspin_core::audio::output::{AudioOutputProvider, SystemAudioProvider};
use musicspin_core::db::{LibraryDb, TrackRecord};
use musicspin_core::ipc::{
    parse_volume_arg, resolve_targets, EqIpcAction, IpcClient, IpcCommand,
};
use musicspin_core::paths::DataDirectory;
use musicspin_core::playlist_io::{export_playlist_file, import_playlist_file, PlaylistFormat};
use musicspin_core::queue::PersistedQueue;
use musicspin_core::radio::{RadioFilter, StationsFile, YearRange};
use musicspin_core::settings::AppSettings;
use musicspin_core::tray::spawn_detached;
use musicspin_core::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];
const DEFAULT_PROTOCOL_VERSION: &str = "2025-06-18";

const SERVER_INSTRUCTIONS: &str = "MusicSpinNano controls a local offline hi-res music player and library. \
Use library tools (search, tracks, albums, artists, playlists, favorites, library_stats) to discover tracks and IDs. \
Use play, queue_add, or radio to start playback (they control an open MusicSpinNano GUI window if running, or automatically start a detached background player with a system tray icon). \
Use status, pause, resume, toggle, stop, next, previous, seek, volume, repeat, shuffle, normalize, equalizer, queue, queue_select, queue_clear, radio_end, and quit_player to control the live player. \
The player stays running after the MCP session closes; call quit_player to stop it.";

#[derive(Debug, Clone)]
pub struct McpOptions {
    pub data_dir: DataDirectory,
    pub null_audio: bool,
    pub exclusive: bool,
    pub device: Option<String>,
    pub no_tray: bool,
}

#[derive(Debug, Deserialize)]
struct JsonRpcRequest {
    jsonrpc: Option<String>,
    #[serde(default)]
    id: Option<Value>,
    method: Option<String>,
    #[serde(default)]
    params: Value,
}

#[derive(Debug, Serialize)]
struct JsonRpcErrorBody {
    code: i64,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<Value>,
}

#[derive(Debug, Serialize)]
struct JsonRpcResponse {
    jsonrpc: &'static str,
    id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<JsonRpcErrorBody>,
}

impl JsonRpcResponse {
    fn ok(id: Value, result: Value) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: Some(result),
            error: None,
        }
    }

    fn err(id: Value, code: i64, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: None,
            error: Some(JsonRpcErrorBody {
                code,
                message: message.into(),
                data: None,
            }),
        }
    }
}

/// Runs the MCP JSON-RPC 2.0 server over `reader` and `writer` until EOF.
pub fn run_mcp_stdio<R: BufRead, W: Write>(
    options: &McpOptions,
    mut reader: R,
    mut writer: W,
) -> Result<()> {
    options.data_dir.ensure_exists()?;
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(resp) = handle_mcp_line(options, trimmed) {
            let encoded = serde_json::to_string(&resp)?;
            writer.write_all(encoded.as_bytes())?;
            writer.write_all(b"\n")?;
            writer.flush()?;
        }
    }
    Ok(())
}

/// Processes a single JSON-RPC 2.0 line and returns `Some(response)` for requests or `None` for notifications.
pub(crate) fn handle_mcp_line(options: &McpOptions, raw_line: &str) -> Option<Value> {
    let req: JsonRpcRequest = match serde_json::from_str(raw_line) {
        Ok(r) => r,
        Err(e) => {
            return Some(
                serde_json::to_value(JsonRpcResponse::err(
                    Value::Null,
                    -32700,
                    format!("Parse error: {e}"),
                ))
                .unwrap(),
            );
        }
    };

    let is_notification = req.id.is_none();
    let id = req.id.unwrap_or(Value::Null);

    if req.jsonrpc.as_deref() != Some("2.0") {
        if is_notification {
            return None;
        }
        return Some(
            serde_json::to_value(JsonRpcResponse::err(
                id,
                -32600,
                "Invalid Request: jsonrpc must be \"2.0\"",
            ))
            .unwrap(),
        );
    }

    let Some(method) = req.method.as_deref() else {
        if is_notification {
            return None;
        }
        return Some(
            serde_json::to_value(JsonRpcResponse::err(
                id,
                -32600,
                "Invalid Request: missing method",
            ))
            .unwrap(),
        );
    };

    // Notifications (no id) must never produce a JSON-RPC response.
    if is_notification {
        return None;
    }

    let resp = match method {
        "initialize" => {
            let requested = req
                .params
                .get("protocolVersion")
                .and_then(|v| v.as_str())
                .unwrap_or(DEFAULT_PROTOCOL_VERSION);
            let negotiated = if SUPPORTED_PROTOCOL_VERSIONS.contains(&requested) {
                requested
            } else {
                DEFAULT_PROTOCOL_VERSION
            };
            JsonRpcResponse::ok(
                id,
                json!({
                    "protocolVersion": negotiated,
                    "capabilities": {
                        "tools": { "listChanged": false }
                    },
                    "serverInfo": {
                        "name": "music-spin-nano",
                        "title": "MusicSpinNano",
                        "version": env!("CARGO_PKG_VERSION")
                    },
                    "instructions": SERVER_INSTRUCTIONS
                }),
            )
        }
        "ping" => JsonRpcResponse::ok(id, json!({})),
        "tools/list" => JsonRpcResponse::ok(id, json!({ "tools": tool_definitions() })),
        "tools/call" => handle_tools_call(options, id, &req.params),
        _ => JsonRpcResponse::err(id, -32601, format!("Method not found: {method}")),
    };

    Some(serde_json::to_value(resp).unwrap())
}

fn handle_tools_call(options: &McpOptions, id: Value, params: &Value) -> JsonRpcResponse {
    let Some(name) = params.get("name").and_then(|v| v.as_str()) else {
        return JsonRpcResponse::err(id, -32602, "Invalid params: missing tool name");
    };
    let args = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    if !args.is_object() {
        return JsonRpcResponse::err(id, -32602, "Invalid params: arguments must be a JSON object");
    }

    if !is_known_tool(name) {
        return JsonRpcResponse::err(id, -32602, format!("Unknown tool: {name}"));
    }

    match dispatch_tool(options, name, &args) {
        Ok(data) => {
            let text = serde_json::to_string(&data).unwrap_or_else(|_| "{}".to_string());
            JsonRpcResponse::ok(
                id,
                json!({
                    "content": [{ "type": "text", "text": text }]
                }),
            )
        }
        Err((code, msg)) => JsonRpcResponse::ok(
            id,
            json!({
                "content": [{ "type": "text", "text": format!("{code}: {msg}") }],
                "isError": true
            }),
        ),
    }
}

type ToolResult = std::result::Result<Value, (&'static str, String)>;

fn map_core_err(err: Error) -> (&'static str, String) {
    match err {
        Error::InvalidArgument(m) => ("usage", m),
        Error::NotFound(m) => ("not_found", m),
        Error::Audio(m) => ("audio_error", m),
        Error::Db(e) => ("db_error", e.to_string()),
        Error::Io(e) => ("io_error", e.to_string()),
        Error::Json(e) => ("json_error", e.to_string()),
    }
}

fn send_live_ipc(options: &McpOptions, command: IpcCommand) -> ToolResult {
    let ipc_path = options.data_dir.ipc_file();
    let resp = match IpcClient::send(&ipc_path, command) {
        Ok(r) => r,
        Err(Error::NotFound(_)) => {
            return Err((
                "player_not_running",
                format!(
                    "No running MusicSpinNano player for '{}'. Start one with the 'play', 'queue_add', or 'radio' tool.",
                    options.data_dir.root().display()
                ),
            ));
        }
        Err(e) => return Err(map_core_err(e)),
    };

    if resp.ok {
        Ok(resp.data.unwrap_or(Value::Null))
    } else {
        let msg = resp
            .error
            .unwrap_or_else(|| "live player rejected command".into());
        let code = match resp.error_code.as_deref() {
            Some("invalid_argument") => "usage",
            Some("not_found") => "not_found",
            Some("unauthorized") => "unauthorized",
            Some("audio_error") => "audio_error",
            _ => "invalid_state",
        };
        Err((code, msg))
    }
}

fn ensure_player_running(options: &McpOptions) -> std::result::Result<bool, (&'static str, String)> {
    let ipc_path = options.data_dir.ipc_file();
    if IpcClient::probe(&ipc_path).is_some() {
        return Ok(false);
    }

    let exe = std::env::current_exe().map_err(|e| ("player_unavailable", e.to_string()))?;
    let mut args = vec![
        "--data-dir".to_string(),
        options.data_dir.root().to_string_lossy().to_string(),
        "serve".to_string(),
        "--ipc".to_string(),
    ];
    if options.null_audio {
        args.push("--null".to_string());
    }
    if options.exclusive {
        args.push("--exclusive".to_string());
    }
    if let Some(dev) = &options.device {
        args.push("--device".to_string());
        args.push(dev.clone());
    }
    if options.no_tray {
        args.push("--no-tray".to_string());
    }

    spawn_detached(&exe, &args, Some(options.data_dir.root()))
        .map_err(|e| ("player_unavailable", format!("failed to start background player: {e}")))?;

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if IpcClient::probe(&ipc_path).is_some() {
            return Ok(true);
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    Err((
        "player_unavailable",
        "background MusicSpinNano player did not become reachable within 5s".into(),
    ))
}

fn opt_str<'a>(args: &'a Value, key: &str) -> std::result::Result<Option<&'a str>, (&'static str, String)> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(("usage", format!("parameter '{key}' must be a string"))),
    }
}

fn req_str<'a>(args: &'a Value, key: &str) -> std::result::Result<&'a str, (&'static str, String)> {
    match opt_str(args, key)? {
        Some(s) if !s.trim().is_empty() => Ok(s),
        _ => Err(("usage", format!("required string parameter '{key}' is missing or empty"))),
    }
}

fn opt_bool(args: &Value, key: &str) -> std::result::Result<Option<bool>, (&'static str, String)> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(("usage", format!("parameter '{key}' must be a boolean"))),
    }
}

fn opt_f64(args: &Value, key: &str) -> std::result::Result<Option<f64>, (&'static str, String)> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_f64()
            .filter(|n| n.is_finite())
            .map(Some)
            .ok_or_else(|| ("usage", format!("parameter '{key}' must be a finite number"))),
    }
}

fn opt_usize(args: &Value, key: &str) -> std::result::Result<Option<usize>, (&'static str, String)> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .map(|n| Some(n as usize))
            .ok_or_else(|| ("usage", format!("parameter '{key}' must be a non-negative integer"))),
    }
}

fn opt_string_list(
    args: &Value,
    key: &str,
) -> std::result::Result<Option<Vec<String>>, (&'static str, String)> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Err(("usage", format!("parameter '{key}' cannot be empty")))
            } else {
                Ok(Some(vec![trimmed.to_string()]))
            }
        }
        Some(Value::Array(arr)) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let s = item
                    .as_str()
                    .ok_or_else(|| ("usage", format!("parameter '{key}' elements must be strings")))?;
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    return Err(("usage", format!("parameter '{key}' contains an empty string")));
                }
                out.push(trimmed.to_string());
            }
            if out.is_empty() {
                Ok(None)
            } else {
                Ok(Some(out))
            }
        }
        Some(_) => Err((
            "usage",
            format!("parameter '{key}' must be a string or array of strings"),
        )),
    }
}

fn track_matches_words(t: &TrackRecord, query: &str) -> bool {
    let words: Vec<String> = query
        .split_whitespace()
        .map(|w| w.to_ascii_lowercase())
        .collect();
    if words.is_empty() {
        return true;
    }
    let haystack = format!(
        "{} {} {} {} {}",
        t.title.to_ascii_lowercase(),
        t.artist.to_ascii_lowercase(),
        t.album_artist.to_ascii_lowercase(),
        t.album.to_ascii_lowercase(),
        t.genre.as_deref().unwrap_or("").to_ascii_lowercase()
    );
    words.iter().all(|w| haystack.contains(w.as_str()))
}

/// Resolves target track IDs/paths from MCP `play` / `queue_add` source parameters.
fn resolve_source_targets(
    db: &LibraryDb,
    args: &Value,
    allow_empty: bool,
) -> std::result::Result<Vec<String>, (&'static str, String)> {
    let targets_list = opt_string_list(args, "targets")?
        .or(opt_string_list(args, "files")?);
    let album = opt_str(args, "album")?;
    let artist = opt_str(args, "artist")?;
    let playlist = opt_str(args, "playlist")?;
    let search = opt_str(args, "search")?;
    let favorites = opt_bool(args, "favorites")?.unwrap_or(false);

    let source_count = [
        targets_list.is_some(),
        album.is_some(),
        artist.is_some() && album.is_none(),
        playlist.is_some(),
        search.is_some(),
        favorites,
    ]
    .into_iter()
    .filter(|&b| b)
    .count();

    if source_count > 1 {
        return Err((
            "usage",
            "specify only one source kind: targets/files, album, artist, playlist, search, or favorites".into(),
        ));
    }
    if source_count == 0 {
        if allow_empty {
            return Ok(Vec::new());
        }
        return Err((
            "usage",
            "specify a source: targets/files, album, artist, playlist, search, or favorites".into(),
        ));
    }

    if let Some(list) = targets_list {
        resolve_targets(db, &list).map_err(map_core_err)?;
        return Ok(list);
    }

    if let Some(album_query) = album {
        let albums = db.list_albums().map_err(map_core_err)?;
        let q = album_query.trim().to_ascii_lowercase();
        let artist_q = artist.map(|a| a.trim().to_ascii_lowercase());
        let matched: Vec<_> = albums
            .into_iter()
            .filter(|a| {
                (a.album_id.eq_ignore_ascii_case(album_query.trim())
                    || a.title.to_ascii_lowercase() == q)
                    && artist_q
                        .as_ref()
                        .map(|aq| a.album_artist.to_ascii_lowercase() == *aq)
                        .unwrap_or(true)
            })
            .collect();
        if matched.is_empty() {
            return Err(("not_found", format!("no album matching '{album_query}'")));
        }
        let tracks = db
            .list_album_tracks(&matched[0].album_id)
            .map_err(map_core_err)?;
        if tracks.is_empty() {
            return Err(("not_found", format!("album '{album_query}' has no tracks")));
        }
        return Ok(tracks.into_iter().map(|t| t.id).collect());
    }

    if let Some(artist_query) = artist {
        let q = artist_query.trim().to_ascii_lowercase();
        let tracks: Vec<String> = db
            .list_tracks(50_000)
            .map_err(map_core_err)?
            .into_iter()
            .filter(|t| {
                t.artist.to_ascii_lowercase() == q || t.album_artist.to_ascii_lowercase() == q
            })
            .map(|t| t.id)
            .collect();
        if tracks.is_empty() {
            return Err(("not_found", format!("no tracks by artist '{artist_query}'")));
        }
        return Ok(tracks);
    }

    if let Some(pl_query) = playlist {
        let playlists = db.list_playlists().map_err(map_core_err)?;
        let Some(found) = playlists.into_iter().find(|p| {
            p.id.eq_ignore_ascii_case(pl_query.trim())
                || p.name.eq_ignore_ascii_case(pl_query.trim())
        }) else {
            return Err(("not_found", format!("playlist '{pl_query}' not found")));
        };
        let tracks = db.list_playlist_tracks(&found.id).map_err(map_core_err)?;
        if tracks.is_empty() {
            return Err(("not_found", format!("playlist '{}' is empty", found.name)));
        }
        return Ok(tracks.into_iter().map(|t| t.id).collect());
    }

    if favorites {
        let tracks = db.list_favorite_tracks().map_err(map_core_err)?;
        if tracks.is_empty() {
            return Err(("not_found", "no favorite tracks in library".into()));
        }
        return Ok(tracks.into_iter().map(|t| t.id).collect());
    }

    if let Some(q) = search {
        let trimmed = q.trim();
        if trimmed.is_empty() {
            return Err(("usage", "search query cannot be empty".into()));
        }
        let tracks: Vec<String> = db
            .list_tracks(50_000)
            .map_err(map_core_err)?
            .into_iter()
            .filter(|t| track_matches_words(t, trimmed))
            .map(|t| t.id)
            .collect();
        if tracks.is_empty() {
            return Err(("not_found", format!("no tracks matching search '{trimmed}'")));
        }
        return Ok(tracks);
    }

    Ok(Vec::new())
}

fn parse_radio_filter_from_args(
    args: &Value,
) -> std::result::Result<RadioFilter, (&'static str, String)> {
    let years = match opt_string_list(args, "years")? {
        Some(list) => {
            let parsed = list
                .iter()
                .map(|y| YearRange::parse(y))
                .collect::<Result<Vec<_>>>()
                .map_err(map_core_err)?;
            Some(parsed)
        }
        None => None,
    };
    Ok(RadioFilter {
        genres: opt_string_list(args, "genres")?,
        artists: opt_string_list(args, "artists")?,
        albums: opt_string_list(args, "albums")?,
        formats: opt_string_list(args, "formats")?,
        years,
        searches: opt_string_list(args, "searches")?,
        hi_res: opt_bool(args, "hires")?.unwrap_or(false),
        favorites: opt_bool(args, "favorites")?.unwrap_or(false),
        prefer_favorites: opt_bool(args, "preferFavorites")?.unwrap_or(false),
        exclude_genres: opt_string_list(args, "excludeGenres")?,
        exclude_artists: opt_string_list(args, "excludeArtists")?,
        exclude_searches: opt_string_list(args, "excludeSearches")?,
        ..Default::default()
    })
}

fn dispatch_tool(options: &McpOptions, name: &str, args: &Value) -> ToolResult {
    let db = LibraryDb::open(&options.data_dir.library_db()).map_err(map_core_err)?;

    match name {
        "status" => {
            let ipc_path = options.data_dir.ipc_file();
            if let Some(ep) = IpcClient::probe(&ipc_path) {
                let live = send_live_ipc(options, IpcCommand::Status)?;
                Ok(json!({
                    "running": true,
                    "pid": ep.pid,
                    "port": ep.port,
                    "status": live
                }))
            } else {
                Ok(json!({
                    "running": false,
                    "message": "No running MusicSpinNano player for this data directory."
                }))
            }
        }
        "play" => {
            let volume = opt_str(args, "volume")?.map(|s| s.to_string());
            if let Some(v) = &volume {
                parse_volume_arg(v, 100.0).map_err(map_core_err)?;
            }
            let shuffle = opt_bool(args, "shuffle")?.unwrap_or(false);
            let start_index = opt_usize(args, "startIndex")?.unwrap_or(0);
            let already_running = IpcClient::probe(&options.data_dir.ipc_file()).is_some();
            let targets = resolve_source_targets(&db, args, already_running)?;
            if targets.is_empty() && !already_running {
                return Err((
                    "usage",
                    "no running player; provide targets/files, album, artist, playlist, search, or favorites".into(),
                ));
            }
            let started = ensure_player_running(options)?;
            if let Some(v) = volume {
                send_live_ipc(options, IpcCommand::Volume { value: Some(v) })?;
            }
            let mut status = send_live_ipc(
                options,
                IpcCommand::Play {
                    targets,
                    shuffle,
                    start_index,
                },
            )?;
            if let Some(obj) = status.as_object_mut() {
                obj.insert("player_started".into(), json!(started));
            }
            Ok(status)
        }
        "pause" => send_live_ipc(options, IpcCommand::Pause),
        "resume" => {
            let mut started = false;
            if IpcClient::probe(&options.data_dir.ipc_file()).is_none() {
                let has_saved = PersistedQueue::load(&options.data_dir.queue_file())
                    .ok()
                    .flatten()
                    .map(|q| !q.items.is_empty())
                    .unwrap_or(false);
                if has_saved {
                    started = ensure_player_running(options)?;
                }
            }
            let mut status = send_live_ipc(options, IpcCommand::Resume)?;
            if started {
                if let Some(obj) = status.as_object_mut() {
                    obj.insert("player_started".into(), json!(true));
                }
            }
            Ok(status)
        }
        "toggle" => send_live_ipc(options, IpcCommand::Toggle),
        "stop" => send_live_ipc(options, IpcCommand::Stop),
        "next" => send_live_ipc(options, IpcCommand::Next),
        "previous" => send_live_ipc(options, IpcCommand::Prev),
        "seek" => {
            let pos = req_str(args, "position")?;
            send_live_ipc(
                options,
                IpcCommand::Seek {
                    target: pos.to_string(),
                },
            )
        }
        "volume" => {
            let level = opt_str(args, "level")?.map(|s| s.to_string());
            let muted = opt_bool(args, "muted")?;
            if let Some(l) = level {
                let mut res = send_live_ipc(options, IpcCommand::Volume { value: Some(l) })?;
                if let Some(m) = muted {
                    res = send_live_ipc(options, IpcCommand::Mute { muted: Some(m) })?;
                }
                Ok(res)
            } else if let Some(m) = muted {
                send_live_ipc(options, IpcCommand::Mute { muted: Some(m) })
            } else {
                send_live_ipc(options, IpcCommand::Volume { value: None })
            }
        }
        "repeat" => {
            let mode = opt_str(args, "mode")?.map(|s| s.to_string());
            send_live_ipc(options, IpcCommand::Repeat { mode })
        }
        "shuffle" => {
            let enabled = match opt_str(args, "mode")?
                .map(|s| s.trim().to_ascii_lowercase())
                .as_deref()
            {
                None => {
                    return send_live_ipc(options, IpcCommand::Status);
                }
                Some("toggle") => None,
                Some("on" | "true" | "yes" | "1") => Some(true),
                Some("off" | "false" | "no" | "0") => Some(false),
                Some(other) => {
                    return Err((
                        "usage",
                        format!("invalid shuffle mode '{other}' (expected on, off, or toggle)"),
                    ));
                }
            };
            send_live_ipc(options, IpcCommand::Shuffle { enabled })
        }
        "normalize" => {
            let mode = opt_str(args, "mode")?.map(|s| s.to_string());
            let target_lufs = opt_f64(args, "target")?;
            let preamp_db = opt_f64(args, "preamp")?;
            send_live_ipc(
                options,
                IpcCommand::Normalize {
                    mode,
                    target_lufs,
                    preamp_db,
                },
            )
        }
        "equalizer" => {
            let enabled = opt_bool(args, "enabled")?;
            let preset = opt_str(args, "preset")?.map(|s| s.to_string());
            let save_name = opt_str(args, "save")?.map(|s| s.to_string());
            let delete_name = opt_str(args, "delete")?.map(|s| s.to_string());
            let band = opt_str(args, "band")?.map(|s| s.to_string());
            let gain = opt_f64(args, "gain")?;
            let preamp = opt_f64(args, "preamp")?;
            let flat = opt_bool(args, "flat")?.unwrap_or(false);

            if band.is_some() != gain.is_some() {
                return Err(("usage", "parameters 'band' and 'gain' must be provided together".into()));
            }

            let mut last: Option<Value> = None;
            if flat {
                last = Some(send_live_ipc(
                    options,
                    IpcCommand::Eq {
                        action: EqIpcAction::Flat,
                    },
                )?);
            }
            if let Some(name) = preset {
                last = Some(send_live_ipc(
                    options,
                    IpcCommand::Eq {
                        action: EqIpcAction::Preset { name },
                    },
                )?);
            }
            if let (Some(b), Some(g)) = (band, gain) {
                last = Some(send_live_ipc(
                    options,
                    IpcCommand::Eq {
                        action: EqIpcAction::SetBand { band: b, db: g },
                    },
                )?);
            }
            if let Some(db) = preamp {
                last = Some(send_live_ipc(
                    options,
                    IpcCommand::Eq {
                        action: EqIpcAction::Preamp { db },
                    },
                )?);
            }
            if let Some(name) = save_name {
                last = Some(send_live_ipc(
                    options,
                    IpcCommand::Eq {
                        action: EqIpcAction::SavePreset { name },
                    },
                )?);
            }
            if let Some(name) = delete_name {
                last = Some(send_live_ipc(
                    options,
                    IpcCommand::Eq {
                        action: EqIpcAction::DeletePreset { name },
                    },
                )?);
            }
            if let Some(on) = enabled {
                last = Some(send_live_ipc(
                    options,
                    IpcCommand::Eq {
                        action: if on {
                            EqIpcAction::On
                        } else {
                            EqIpcAction::Off
                        },
                    },
                )?);
            }
            match last {
                Some(v) => Ok(v),
                None => send_live_ipc(
                    options,
                    IpcCommand::Eq {
                        action: EqIpcAction::Show,
                    },
                ),
            }
        }
        "queue" => {
            let offset = opt_usize(args, "offset")?.unwrap_or(0);
            let limit = opt_usize(args, "limit")?.unwrap_or(50).clamp(1, 500);
            let q = send_live_ipc(options, IpcCommand::Queue)?;
            let all_items = q["items"].as_array().cloned().unwrap_or_default();
            let total = all_items.len();
            let items: Vec<Value> = all_items.into_iter().skip(offset).take(limit).collect();
            Ok(json!({
                "total": total,
                "offset": offset,
                "limit": limit,
                "count": items.len(),
                "current_index": q["current_index"],
                "is_radio": q["is_radio"],
                "items": items
            }))
        }
        "queue_add" => {
            let play_next = match opt_str(args, "position")?
                .map(|s| s.trim().to_ascii_lowercase())
                .as_deref()
            {
                None | Some("end") => false,
                Some("next" | "upnext") => true,
                Some(other) => {
                    return Err((
                        "usage",
                        format!("invalid queue_add position '{other}' (expected 'end' or 'next')"),
                    ));
                }
            };
            let targets = resolve_source_targets(&db, args, false)?;
            let started = ensure_player_running(options)?;
            let mut status =
                send_live_ipc(options, IpcCommand::QueueAdd { targets, play_next })?;
            if let Some(obj) = status.as_object_mut() {
                obj.insert("player_started".into(), json!(started));
            }
            Ok(status)
        }
        "queue_remove" => {
            let index = if let Some(pos) = opt_usize(args, "position")? {
                if pos == 0 {
                    return Err(("usage", "position is 1-based and must be >= 1".into()));
                }
                pos - 1
            } else if let Some(idx) = opt_usize(args, "index")? {
                idx
            } else {
                return Err(("usage", "provide 0-based 'index' or 1-based 'position'".into()));
            };
            send_live_ipc(options, IpcCommand::QueueRemove { index })
        }
        "queue_move" => {
            let from = opt_usize(args, "from")?
                .ok_or_else(|| ("usage", "required integer parameter 'from' is missing".into()))?;
            let to = opt_usize(args, "to")?
                .ok_or_else(|| ("usage", "required integer parameter 'to' is missing".into()))?;
            send_live_ipc(options, IpcCommand::QueueMove { from, to })
        }
        "queue_select" => {
            let paused = opt_bool(args, "paused")?.unwrap_or(false);
            let index = if let Some(pos) = opt_usize(args, "position")? {
                if pos == 0 {
                    return Err(("usage", "position is 1-based and must be >= 1".into()));
                }
                pos - 1
            } else if let Some(idx) = opt_usize(args, "index")? {
                idx
            } else {
                return Err(("usage", "provide 1-based 'position' or 0-based 'index'".into()));
            };
            send_live_ipc(
                options,
                IpcCommand::QueueSelect {
                    index,
                    auto_play: !paused,
                },
            )
        }
        "queue_clear" => send_live_ipc(options, IpcCommand::QueueClear),
        "quit_player" => {
            let ipc_path = options.data_dir.ipc_file();
            if let Some(ep) = IpcClient::probe(&ipc_path) {
                let _ = send_live_ipc(options, IpcCommand::Quit)?;
                Ok(json!({ "stopped": true, "pid": ep.pid }))
            } else {
                Ok(json!({ "stopped": false }))
            }
        }
        "radio" => {
            let filter = if let Some(station_name) = opt_str(args, "station")? {
                let stations =
                    StationsFile::load(&options.data_dir.stations_file()).map_err(map_core_err)?;
                let Some(found) = stations
                    .saved
                    .into_iter()
                    .find(|s| s.name.eq_ignore_ascii_case(station_name.trim()))
                else {
                    return Err(("not_found", format!("saved station '{station_name}' not found")));
                };
                found.filter
            } else {
                parse_radio_filter_from_args(args)?
            };
            let pool = db.radio_pool(&filter).map_err(map_core_err)?;
            if pool.is_empty() {
                return Err((
                    "not_found",
                    format!("no library tracks match radio filter ({})", filter.describe()),
                ));
            }
            let started = ensure_player_running(options)?;
            let mut status = send_live_ipc(options, IpcCommand::RadioStart { filter })?;
            if let Some(obj) = status.as_object_mut() {
                obj.insert("player_started".into(), json!(started));
            }
            Ok(status)
        }
        "radio_end" => send_live_ipc(options, IpcCommand::RadioEnd),
        "radio_stations" => {
            let stations =
                StationsFile::load(&options.data_dir.stations_file()).map_err(map_core_err)?;
            serde_json::to_value(stations).map_err(|e| ("json_error", e.to_string()))
        }
        "radio_save" => {
            let station_name = req_str(args, "name")?.trim().to_string();
            let replace = opt_bool(args, "replace")?.unwrap_or(false);
            let filter = parse_radio_filter_from_args(args)?;
            let mut stations =
                StationsFile::load(&options.data_dir.stations_file()).map_err(map_core_err)?;
            stations
                .save_station(station_name.clone(), filter.clone(), replace)
                .map_err(map_core_err)?;
            stations
                .save(&options.data_dir.stations_file())
                .map_err(map_core_err)?;
            Ok(json!({
                "name": station_name,
                "description": filter.describe()
            }))
        }
        "radio_delete" => {
            let station_name = req_str(args, "name")?.trim().to_string();
            let mut stations =
                StationsFile::load(&options.data_dir.stations_file()).map_err(map_core_err)?;
            if !stations.delete_station(&station_name) {
                return Err(("not_found", format!("saved station '{station_name}' not found")));
            }
            stations
                .save(&options.data_dir.stations_file())
                .map_err(map_core_err)?;
            Ok(json!({ "deleted": true, "name": station_name }))
        }
        "library_stats" => {
            let stats = db.stats().map_err(map_core_err)?;
            let settings =
                AppSettings::load(&options.data_dir.settings_file()).map_err(map_core_err)?;
            Ok(json!({
                "stats": stats,
                "settings": settings
            }))
        }
        "search" => {
            let text = req_str(args, "text")?.trim();
            let limit = opt_usize(args, "limit")?.unwrap_or(20).clamp(1, 200);
            let q = text.to_ascii_lowercase();
            let all_tracks = db.list_tracks(50_000).map_err(map_core_err)?;
            let matched_tracks: Vec<TrackRecord> = all_tracks
                .into_iter()
                .filter(|t| track_matches_words(t, text))
                .collect();
            let albums: Vec<_> = db
                .list_albums()
                .map_err(map_core_err)?
                .into_iter()
                .filter(|a| {
                    a.title.to_ascii_lowercase().contains(&q)
                        || a.album_artist.to_ascii_lowercase().contains(&q)
                })
                .take(limit)
                .collect();
            let total_tracks = matched_tracks.len();
            let page_tracks: Vec<TrackRecord> = matched_tracks.into_iter().take(limit).collect();
            Ok(json!({
                "query": text,
                "albums": albums,
                "tracks": {
                    "total": total_tracks,
                    "count": page_tracks.len(),
                    "items": page_tracks
                }
            }))
        }
        "tracks" => {
            let artist_filter = opt_str(args, "artist")?.map(|s| s.trim().to_ascii_lowercase());
            let album_filter = opt_str(args, "album")?.map(|s| s.trim().to_ascii_lowercase());
            let search_filter = opt_str(args, "search")?.map(|s| s.trim().to_string());
            let hires_only = opt_bool(args, "hiresOnly")?.unwrap_or(false);
            let favorites_only = opt_bool(args, "favorites")?.unwrap_or(false);
            let offset = opt_usize(args, "offset")?.unwrap_or(0);
            let limit = opt_usize(args, "limit")?.unwrap_or(50).clamp(1, 500);

            let fav_ids = if favorites_only {
                Some(db.list_favorite_ids().map_err(map_core_err)?)
            } else {
                None
            };
            let matched: Vec<TrackRecord> = db
                .list_tracks(50_000)
                .map_err(map_core_err)?
                .into_iter()
                .filter(|t| {
                    if hires_only && !t.is_hi_res {
                        return false;
                    }
                    if let Some(favs) = &fav_ids {
                        if !favs.contains(&t.id) {
                            return false;
                        }
                    }
                    if let Some(a) = &artist_filter {
                        if t.artist.to_ascii_lowercase() != *a
                            && t.album_artist.to_ascii_lowercase() != *a
                        {
                            return false;
                        }
                    }
                    if let Some(al) = &album_filter {
                        if t.album.to_ascii_lowercase() != *al
                            && t.album_id.to_ascii_lowercase() != *al
                        {
                            return false;
                        }
                    }
                    if let Some(q) = &search_filter {
                        if !track_matches_words(t, q) {
                            return false;
                        }
                    }
                    true
                })
                .collect();
            let total = matched.len();
            let items: Vec<TrackRecord> = matched.into_iter().skip(offset).take(limit).collect();
            Ok(json!({
                "total": total,
                "offset": offset,
                "limit": limit,
                "count": items.len(),
                "items": items
            }))
        }
        "albums" => {
            let artist_filter = opt_str(args, "artist")?.map(|s| s.trim().to_ascii_lowercase());
            let title_filter = opt_str(args, "title")?.map(|s| s.trim().to_ascii_lowercase());
            let hires_only = opt_bool(args, "hiresOnly")?.unwrap_or(false);
            let offset = opt_usize(args, "offset")?.unwrap_or(0);
            let limit = opt_usize(args, "limit")?.unwrap_or(50).clamp(1, 500);

            let matched: Vec<_> = db
                .list_albums()
                .map_err(map_core_err)?
                .into_iter()
                .filter(|a| {
                    if hires_only && !a.is_hi_res {
                        return false;
                    }
                    if let Some(art) = &artist_filter {
                        if a.album_artist.to_ascii_lowercase() != *art {
                            return false;
                        }
                    }
                    if let Some(t) = &title_filter {
                        if !a.title.to_ascii_lowercase().contains(t.as_str()) {
                            return false;
                        }
                    }
                    true
                })
                .collect();
            let total = matched.len();
            let items: Vec<_> = matched.into_iter().skip(offset).take(limit).collect();
            Ok(json!({
                "total": total,
                "offset": offset,
                "limit": limit,
                "count": items.len(),
                "items": items
            }))
        }
        "artists" => {
            let name_filter = opt_str(args, "name")?.map(|s| s.trim().to_ascii_lowercase());
            let offset = opt_usize(args, "offset")?.unwrap_or(0);
            let limit = opt_usize(args, "limit")?.unwrap_or(100).clamp(1, 500);

            let mut by_artist: BTreeMap<String, (String, usize)> = BTreeMap::new();
            for t in db.list_tracks(50_000).map_err(map_core_err)? {
                let display = if !t.album_artist.trim().is_empty() {
                    t.album_artist.trim().to_string()
                } else if !t.artist.trim().is_empty() {
                    t.artist.trim().to_string()
                } else {
                    "Unknown Artist".to_string()
                };
                let key = display.to_ascii_lowercase();
                if let Some(nf) = &name_filter {
                    if !key.contains(nf.as_str()) {
                        continue;
                    }
                }
                let entry = by_artist.entry(key).or_insert((display, 0));
                entry.1 += 1;
            }
            let total = by_artist.len();
            let items: Vec<Value> = by_artist
                .into_values()
                .skip(offset)
                .take(limit)
                .map(|(artist_name, track_count)| {
                    json!({ "name": artist_name, "track_count": track_count })
                })
                .collect();
            Ok(json!({
                "total": total,
                "offset": offset,
                "limit": limit,
                "count": items.len(),
                "items": items
            }))
        }
        "favorites" => {
            let offset = opt_usize(args, "offset")?.unwrap_or(0);
            let limit = opt_usize(args, "limit")?.unwrap_or(50).clamp(1, 500);
            let all = db.list_favorite_tracks().map_err(map_core_err)?;
            let total = all.len();
            let items: Vec<TrackRecord> = all.into_iter().skip(offset).take(limit).collect();
            Ok(json!({
                "total": total,
                "offset": offset,
                "limit": limit,
                "count": items.len(),
                "items": items
            }))
        }
        "favorite_toggle" => {
            let current = opt_bool(args, "current")?.unwrap_or(false);
            let track_id = if current {
                let live = send_live_ipc(options, IpcCommand::Status)?;
                live["playback"]["current_track"]["id"]
                    .as_str()
                    .filter(|id| !id.is_empty() && !id.starts_with("direct:"))
                    .map(|s| s.to_string())
                    .ok_or_else(|| {
                        (
                            "not_found",
                            "no library track is currently playing".to_string(),
                        )
                    })?
            } else {
                req_str(args, "trackId")?.trim().to_string()
            };
            let is_fav = db.toggle_favorite(&track_id).map_err(map_core_err)?;
            Ok(json!({ "track_id": track_id, "favorite": is_fav }))
        }
        "playlists" => {
            let list = db.list_playlists().map_err(map_core_err)?;
            Ok(json!({ "total": list.len(), "items": list }))
        }
        "playlist_show" => {
            let q = req_str(args, "name")?.trim();
            let playlists = db.list_playlists().map_err(map_core_err)?;
            let Some(pl) = playlists
                .into_iter()
                .find(|p| p.id.eq_ignore_ascii_case(q) || p.name.eq_ignore_ascii_case(q))
            else {
                return Err(("not_found", format!("playlist '{q}' not found")));
            };
            let tracks = db.list_playlist_tracks(&pl.id).map_err(map_core_err)?;
            Ok(json!({
                "playlist": pl,
                "tracks": tracks
            }))
        }
        "playlist_create" => {
            let pl_name = req_str(args, "name")?;
            let created = db.create_playlist(pl_name).map_err(map_core_err)?;
            serde_json::to_value(created).map_err(|e| ("json_error", e.to_string()))
        }
        "playlist_rename" => {
            let pl_name = req_str(args, "name")?;
            let new_name = req_str(args, "newName")?;
            let renamed = db.rename_playlist(pl_name, new_name).map_err(map_core_err)?;
            serde_json::to_value(renamed).map_err(|e| ("json_error", e.to_string()))
        }
        "playlist_delete" => {
            let pl_name = req_str(args, "name")?;
            let deleted = db.delete_playlist(pl_name).map_err(map_core_err)?;
            if !deleted {
                return Err(("not_found", format!("playlist '{pl_name}' not found")));
            }
            Ok(json!({ "deleted": true, "name": pl_name }))
        }
        "playlist_add" => {
            let pl_name = req_str(args, "name")?;
            let Some(pl) = db.find_playlist(pl_name).map_err(map_core_err)? else {
                return Err(("not_found", format!("playlist '{pl_name}' not found")));
            };
            let targets = resolve_source_targets(&db, args, false)?;
            let tracks = resolve_targets(&db, &targets).map_err(map_core_err)?;
            for t in &tracks {
                db.add_track_to_playlist(&pl.id, t).map_err(map_core_err)?;
            }
            Ok(json!({ "playlist": pl.name, "added": tracks.len() }))
        }
        "playlist_remove" => {
            let pl_name = req_str(args, "name")?;
            let pos = opt_usize(args, "position")?
                .ok_or_else(|| ("usage", "required 1-based 'position' is missing".into()))?;
            if pos == 0 {
                return Err(("usage", "position is 1-based and must be >= 1".into()));
            }
            db.remove_playlist_entry(pl_name, pos - 1)
                .map_err(map_core_err)?;
            Ok(json!({ "playlist": pl_name, "removed_position": pos }))
        }
        "playlist_clear" => {
            let pl_name = req_str(args, "name")?;
            let removed = db.clear_playlist(pl_name).map_err(map_core_err)?;
            Ok(json!({ "playlist": pl_name, "removed": removed }))
        }
        "playlist_import" => {
            let file = PathBuf::from(req_str(args, "file")?);
            let name = opt_str(args, "name")?;
            let replace = opt_bool(args, "replace")?.unwrap_or(false);
            let report =
                import_playlist_file(&db, &file, name, replace).map_err(map_core_err)?;
            serde_json::to_value(report).map_err(|e| ("json_error", e.to_string()))
        }
        "playlist_export" => {
            let pl_name = req_str(args, "name")?;
            let file = PathBuf::from(req_str(args, "file")?);
            let fmt = opt_str(args, "format")?
                .map(PlaylistFormat::parse)
                .transpose()
                .map_err(map_core_err)?;
            let relative = opt_bool(args, "relative")?.unwrap_or(false);
            let force = opt_bool(args, "overwrite")?.unwrap_or(false);
            let report = export_playlist_file(&db, pl_name, &file, fmt, relative, force)
                .map_err(map_core_err)?;
            serde_json::to_value(report).map_err(|e| ("json_error", e.to_string()))
        }
        "devices" => {
            let devs = SystemAudioProvider.list_devices().map_err(map_core_err)?;
            serde_json::to_value(devs).map_err(|e| ("json_error", e.to_string()))
        }
        _ => Err(("usage", format!("unknown tool '{name}'"))),
    }
}

fn tool_def(
    name: &str,
    description: &str,
    properties: Value,
    required: &[&str],
    read_only: bool,
) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": {
            "type": "object",
            "properties": properties,
            "required": required
        },
        "annotations": {
            "readOnlyHint": read_only
        }
    })
}

fn is_known_tool(name: &str) -> bool {
    matches!(
        name,
        "status"
            | "play"
            | "pause"
            | "resume"
            | "toggle"
            | "stop"
            | "next"
            | "previous"
            | "seek"
            | "volume"
            | "repeat"
            | "shuffle"
            | "normalize"
            | "equalizer"
            | "queue"
            | "queue_add"
            | "queue_remove"
            | "queue_move"
            | "queue_select"
            | "queue_clear"
            | "quit_player"
            | "radio"
            | "radio_end"
            | "radio_stations"
            | "radio_save"
            | "radio_delete"
            | "library_stats"
            | "search"
            | "tracks"
            | "albums"
            | "artists"
            | "favorites"
            | "favorite_toggle"
            | "playlists"
            | "playlist_show"
            | "playlist_create"
            | "playlist_rename"
            | "playlist_delete"
            | "playlist_add"
            | "playlist_remove"
            | "playlist_clear"
            | "playlist_import"
            | "playlist_export"
            | "devices"
    )
}

pub(crate) fn tool_definitions() -> Vec<Value> {
    let source_props = json!({
        "targets": { "type": "array", "items": { "type": "string" }, "description": "Library track IDs or audio file paths." },
        "files": { "type": "array", "items": { "type": "string" }, "description": "Alias for targets: audio file paths or track IDs." },
        "album": { "type": "string", "description": "Exact album title (case-insensitive) or album_id." },
        "artist": { "type": "string", "description": "Exact artist name (case-insensitive); optionally narrows album." },
        "playlist": { "type": "string", "description": "Saved playlist name or ID." },
        "search": { "type": "string", "description": "Match library tracks containing all words." },
        "favorites": { "type": "boolean", "description": "Play/queue favorite tracks." }
    });

    let mut playlist_add_props = source_props.clone();
    if let Some(map) = playlist_add_props.as_object_mut() {
        map.insert("name".into(), json!({ "type": "string", "description": "Playlist name or ID." }));
    }

    let mut queue_add_props = source_props.clone();
    if let Some(map) = queue_add_props.as_object_mut() {
        map.insert("position".into(), json!({ "type": "string", "enum": ["end", "next"], "description": "'end' (default) appends to queue; 'next' inserts immediately after current track." }));
    }

    let mut play_props = source_props;
    if let Some(map) = play_props.as_object_mut() {
        map.insert("shuffle".into(), json!({ "type": "boolean", "description": "Enable shuffle for the new queue." }));
        map.insert("startIndex".into(), json!({ "type": "integer", "minimum": 0, "description": "0-based start index within the queue." }));
        map.insert("volume".into(), json!({ "type": "string", "description": "Set volume before playback starts (e.g. '20%', '0.5', '-6db')." }));
    }

    let radio_filter_props = json!({
        "genres": { "type": "array", "items": { "type": "string" } },
        "artists": { "type": "array", "items": { "type": "string" } },
        "albums": { "type": "array", "items": { "type": "string" } },
        "formats": { "type": "array", "items": { "type": "string" } },
        "years": { "type": "array", "items": { "type": "string" }, "description": "Year or range e.g. '1990-1999'." },
        "searches": { "type": "array", "items": { "type": "string" } },
        "hires": { "type": "boolean" },
        "favorites": { "type": "boolean" },
        "preferFavorites": { "type": "boolean" },
        "excludeGenres": { "type": "array", "items": { "type": "string" } },
        "excludeArtists": { "type": "array", "items": { "type": "string" } },
        "excludeSearches": { "type": "array", "items": { "type": "string" } }
    });

    let mut radio_props = radio_filter_props.clone();
    if let Some(map) = radio_props.as_object_mut() {
        map.insert("station".into(), json!({ "type": "string", "description": "Start a saved station by name." }));
    }

    let mut radio_save_props = radio_filter_props;
    if let Some(map) = radio_save_props.as_object_mut() {
        map.insert("name".into(), json!({ "type": "string", "description": "Station name." }));
        map.insert("replace".into(), json!({ "type": "boolean", "description": "Overwrite existing station with same name." }));
    }

    vec![
        tool_def("status", "Show live player state, track, position, volume, EQ, and normalization (returns running=false when idle).", json!({}), &[], true),
        tool_def("play", "Replace the queue and start playback. Controls an open GUI app or auto-starts a detached background player + tray.", play_props, &[], false),
        tool_def("pause", "Pause playback on the running player.", json!({}), &[], false),
        tool_def("resume", "Resume playback on the running player.", json!({}), &[], false),
        tool_def("toggle", "Toggle play/pause on the running player.", json!({}), &[], false),
        tool_def("stop", "Stop playback and rewind on the running player (keeps queue).", json!({}), &[], false),
        tool_def("next", "Skip to the next track in the queue.", json!({}), &[], false),
        tool_def("previous", "Go to the previous track (or restart current track after 3s).", json!({}), &[], false),
        tool_def("seek", "Seek in the current track using absolute ('90', '1:30') or relative ('+10', '-10') syntax.", json!({ "position": { "type": "string", "description": "Seek target e.g. '90', '1:30', '+15', '-10'." } }), &["position"], false),
        tool_def("volume", "Get or set volume ('0.5', '50%', '-6db', '+10%', '-0.1') and/or mute state.", json!({ "level": { "type": "string" }, "muted": { "type": "boolean" } }), &[], false),
        tool_def("repeat", "Get or set repeat mode ('off', 'one', 'all').", json!({ "mode": { "type": "string", "enum": ["off", "one", "all"] } }), &[], false),
        tool_def("shuffle", "Get, set, or toggle shuffle mode ('on', 'off', 'toggle').", json!({ "mode": { "type": "string", "enum": ["on", "off", "toggle"] } }), &[], false),
        tool_def("normalize", "Get or configure ReplayGain volume levelling (mode, target LUFS -30..-8, preamp -12..+12 dB).", json!({ "mode": { "type": "string", "enum": ["off", "track", "album", "auto"] }, "target": { "type": "number", "minimum": -30.0, "maximum": -8.0 }, "preamp": { "type": "number", "minimum": -12.0, "maximum": 12.0 } }), &[], false),
        tool_def("equalizer", "Get or configure the 10-band graphic equalizer (enabled, preset, single band + gain, preamp, save/delete user preset, or flat reset).", json!({ "enabled": { "type": "boolean" }, "preset": { "type": "string" }, "band": { "type": "string", "description": "1..10 or frequency e.g. '62.5', '1k', '16k'." }, "gain": { "type": "number", "minimum": -12.0, "maximum": 12.0 }, "preamp": { "type": "number", "minimum": -12.0, "maximum": 12.0 }, "save": { "type": "string", "description": "Save current gains as a custom user preset." }, "delete": { "type": "string", "description": "Delete a custom user preset." }, "flat": { "type": "boolean" } }), &[], false),
        tool_def("queue", "List tracks in the live playback queue.", json!({ "offset": { "type": "integer", "minimum": 0 }, "limit": { "type": "integer", "minimum": 1, "maximum": 500 } }), &[], true),
        tool_def("queue_add", "Append or Play-Next tracks into the live queue (auto-starts detached player if needed).", queue_add_props, &[], false),
        tool_def("queue_remove", "Remove a non-active entry from the live queue by 0-based index or 1-based position.", json!({ "index": { "type": "integer", "minimum": 0 }, "position": { "type": "integer", "minimum": 1 } }), &[], false),
        tool_def("queue_move", "Move a live queue entry from 0-based 'from' index to 0-based 'to' index.", json!({ "from": { "type": "integer", "minimum": 0 }, "to": { "type": "integer", "minimum": 0 } }), &["from", "to"], false),
        tool_def("queue_select", "Jump to a 1-based position (or 0-based index) in the live queue.", json!({ "position": { "type": "integer", "minimum": 1 }, "index": { "type": "integer", "minimum": 0 }, "paused": { "type": "boolean" } }), &[], false),
        tool_def("queue_clear", "Stop playback and clear the live queue.", json!({}), &[], false),
        tool_def("quit_player", "Shut down the running player (GUI or background daemon).", json!({}), &[], false),
        tool_def("radio", "Start endless offline library radio matching filters or a saved station (auto-starts player if needed).", radio_props, &[], false),
        tool_def("radio_end", "End the active radio station while keeping the current track playing.", json!({}), &[], false),
        tool_def("radio_stations", "List saved and recent radio stations.", json!({}), &[], true),
        tool_def("radio_save", "Save a named radio station into stations.json.", radio_save_props, &["name"], false),
        tool_def("radio_delete", "Delete a saved radio station by name.", json!({ "name": { "type": "string" } }), &["name"], false),
        tool_def("library_stats", "Show library totals (folders, tracks, albums, playlists, favorites) and settings.", json!({}), &[], true),
        tool_def("search", "Search library albums and tracks by text (case-insensitive multi-word).", json!({ "text": { "type": "string" }, "limit": { "type": "integer", "minimum": 1, "maximum": 200 } }), &["text"], true),
        tool_def("tracks", "List library tracks with optional artist, album, search, hiresOnly, favorites, offset, and limit filters.", json!({ "artist": { "type": "string" }, "album": { "type": "string" }, "search": { "type": "string" }, "hiresOnly": { "type": "boolean" }, "favorites": { "type": "boolean" }, "offset": { "type": "integer", "minimum": 0 }, "limit": { "type": "integer", "minimum": 1, "maximum": 500 } }), &[], true),
        tool_def("albums", "List library albums with optional artist, title, hiresOnly, offset, and limit filters.", json!({ "artist": { "type": "string" }, "title": { "type": "string" }, "hiresOnly": { "type": "boolean" }, "offset": { "type": "integer", "minimum": 0 }, "limit": { "type": "integer", "minimum": 1, "maximum": 500 } }), &[], true),
        tool_def("artists", "List library artists with track counts.", json!({ "name": { "type": "string" }, "offset": { "type": "integer", "minimum": 0 }, "limit": { "type": "integer", "minimum": 1, "maximum": 500 } }), &[], true),
        tool_def("favorites", "List favorite library tracks.", json!({ "offset": { "type": "integer", "minimum": 0 }, "limit": { "type": "integer", "minimum": 1, "maximum": 500 } }), &[], true),
        tool_def("favorite_toggle", "Toggle favorite status for a trackId or the currently playing track (current=true).", json!({ "trackId": { "type": "string" }, "current": { "type": "boolean" } }), &[], false),
        tool_def("playlists", "List saved playlists.", json!({}), &[], true),
        tool_def("playlist_show", "Show tracks inside a saved playlist by name or ID.", json!({ "name": { "type": "string" } }), &["name"], true),
        tool_def("playlist_create", "Create a new empty playlist.", json!({ "name": { "type": "string" } }), &["name"], false),
        tool_def("playlist_rename", "Rename an existing playlist.", json!({ "name": { "type": "string" }, "newName": { "type": "string" } }), &["name", "newName"], false),
        tool_def("playlist_delete", "Delete a saved playlist (music files are untouched).", json!({ "name": { "type": "string" } }), &["name"], false),
        tool_def("playlist_add", "Add tracks (by targets/files, album, artist, search, or favorites) to a playlist.", playlist_add_props, &["name"], false),
        tool_def("playlist_remove", "Remove a 1-based entry from a playlist.", json!({ "name": { "type": "string" }, "position": { "type": "integer", "minimum": 1 } }), &["name", "position"], false),
        tool_def("playlist_clear", "Remove all entries from a playlist while keeping it.", json!({ "name": { "type": "string" } }), &["name"], false),
        tool_def("playlist_import", "Import an M3U, M3U8, or PLS file as a saved playlist.", json!({ "file": { "type": "string" }, "name": { "type": "string" }, "replace": { "type": "boolean" } }), &["file"], false),
        tool_def("playlist_export", "Export a saved playlist to M3U8, M3U, or PLS.", json!({ "name": { "type": "string" }, "file": { "type": "string" }, "format": { "type": "string", "enum": ["m3u8", "m3u", "pls"] }, "relative": { "type": "boolean" }, "overwrite": { "type": "boolean" } }), &["name", "file"], false),
        tool_def("devices", "List available audio output devices.", json!({}), &[], true),
    ]
}

#[allow(dead_code)]
fn _assert_data_dir_path(_p: &PathBuf) {}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    fn test_opts(dir: &std::path::Path) -> McpOptions {
        McpOptions {
            data_dir: DataDirectory::new(dir.to_path_buf()),
            null_audio: true,
            exclusive: false,
            device: None,
            no_tray: true,
        }
    }

    #[test]
    fn mcp_protocol_handles_initialize_notifications_ping_list_and_jsonrpc_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let opts = test_opts(&tmp.path().join("data"));
        opts.data_dir.ensure_exists().unwrap();

        // 1. Initialize negotiates supported protocolVersion
        let init_resp = handle_mcp_line(
            &opts,
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}"#,
        )
        .unwrap();
        assert_eq!(init_resp["jsonrpc"], "2.0");
        assert_eq!(init_resp["id"], 1);
        assert_eq!(init_resp["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(init_resp["result"]["serverInfo"]["name"], "music-spin-nano");
        assert!(init_resp["result"]["instructions"].as_str().unwrap().contains("MusicSpinNano"));

        // Unsupported protocol version falls back to default
        let init_fallback = handle_mcp_line(
            &opts,
            r#"{"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocolVersion":"1999-01-01"}}"#,
        )
        .unwrap();
        assert_eq!(
            init_fallback["result"]["protocolVersion"],
            DEFAULT_PROTOCOL_VERSION
        );

        // 2. Notifications return None (no stdout response per JSON-RPC 2.0)
        assert!(handle_mcp_line(&opts, r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#).is_none());
        assert!(handle_mcp_line(&opts, r#"{"jsonrpc":"2.0","method":"notifications/cancelled"}"#).is_none());

        // 3. Ping returns empty object
        let ping = handle_mcp_line(&opts, r#"{"jsonrpc":"2.0","id":"p1","method":"ping"}"#).unwrap();
        assert_eq!(ping["id"], "p1");
        assert_eq!(ping["result"], json!({}));

        // 4. tools/list returns all 44 well-formed schemas and every listed tool is recognized
        let list = handle_mcp_line(&opts, r#"{"jsonrpc":"2.0","id":3,"method":"tools/list"}"#).unwrap();
        let tools = list["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 44);
        for t in tools {
            let name = t["name"].as_str().unwrap();
            assert!(is_known_tool(name), "listed tool '{name}' not in is_known_tool");
            assert!(t["description"].as_str().unwrap().len() > 5);
            assert_eq!(t["inputSchema"]["type"], "object");
            assert!(t["annotations"]["readOnlyHint"].is_boolean());
        }

        // 5. Malformed JSON -> -32700 Parse error
        let parse_err = handle_mcp_line(&opts, "{not json").unwrap();
        assert_eq!(parse_err["error"]["code"], -32700);
        assert!(parse_err["id"].is_null());

        // 6. Wrong jsonrpc version -> -32600 Invalid Request
        let bad_ver = handle_mcp_line(&opts, r#"{"jsonrpc":"1.0","id":4,"method":"ping"}"#).unwrap();
        assert_eq!(bad_ver["error"]["code"], -32600);

        // 7. Unknown method -> -32601 Method not found
        let bad_method = handle_mcp_line(&opts, r#"{"jsonrpc":"2.0","id":5,"method":"bogus/method"}"#).unwrap();
        assert_eq!(bad_method["error"]["code"], -32601);

        // 8. Unknown tool -> -32602 Invalid params
        let bad_tool = handle_mcp_line(
            &opts,
            r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"does_not_exist","arguments":{}}}"#,
        )
        .unwrap();
        assert_eq!(bad_tool["error"]["code"], -32602);

        // 9. Non-object arguments -> -32602 Invalid params
        let bad_args = handle_mcp_line(
            &opts,
            r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"status","arguments":"oops"}}"#,
        )
        .unwrap();
        assert_eq!(bad_args["error"]["code"], -32602);
    }

    #[test]
    fn mcp_stdio_loop_returns_structured_tool_errors_and_recovers_cleanly() {
        let tmp = tempfile::tempdir().unwrap();
        let opts = test_opts(&tmp.path().join("data"));

        let input = concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"status","arguments":{}}}"#, "\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"pause","arguments":{}}}"#, "\n",
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"search","arguments":{"text":"   "}}}"#, "\n",
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"playlist_create","arguments":{"name":"Late Night"}}}"#, "\n",
            r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"playlists","arguments":{}}}"#, "\n",
            r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"playlist_show","arguments":{"name":"Missing"}}}"#, "\n",
            r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"quit_player","arguments":{}}}"#, "\n",
        );

        let mut out_bytes = Vec::new();
        run_mcp_stdio(&opts, Cursor::new(input.as_bytes()), &mut out_bytes).unwrap();
        let lines: Vec<Value> = String::from_utf8(out_bytes)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 7);

        // 1. status when idle is NOT an error (running=false)
        assert!(lines[0]["result"].get("isError").is_none());
        let st_payload: Value =
            serde_json::from_str(lines[0]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(st_payload["running"], false);

        // 2. pause with no player -> isError=true + player_not_running
        assert_eq!(lines[1]["result"]["isError"], true);
        assert!(lines[1]["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("player_not_running:"));

        // 3. blank search -> isError=true + usage
        assert_eq!(lines[2]["result"]["isError"], true);
        assert!(lines[2]["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("usage:"));

        // 4 & 5. playlist_create -> playlists lists it
        assert!(lines[3]["result"].get("isError").is_none());
        let pls: Value =
            serde_json::from_str(lines[4]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(pls["total"], 1);
        assert_eq!(pls["items"][0]["name"], "Late Night");

        // 6. missing playlist -> isError=true + not_found
        assert_eq!(lines[5]["result"]["isError"], true);
        assert!(lines[5]["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("not_found:"));

        // 7. quit_player when idle -> stopped=false (not an error)
        let quit: Value =
            serde_json::from_str(lines[6]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(quit["stopped"], false);
    }
}
