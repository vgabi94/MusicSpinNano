use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

fn cli_bin() -> &'static str {
    env!("CARGO_BIN_EXE_music-spin-nano")
}

fn run_cli(data_dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new(cli_bin())
        .arg("--data-dir")
        .arg(data_dir)
        .arg("--json")
        .args(args)
        .output()
        .expect("failed to execute music-spin-nano")
}

fn write_wav(path: &Path, sample_rate: u32, bits: u16) {
    let channels: u16 = 2;
    let frames: u32 = sample_rate / 2;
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
fn cli_happy_path_library_scan_cover_radio_and_settings() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let music_dir = tmp.path().join("music").join("Kavinsky").join("OutRun");
    std::fs::create_dir_all(&music_dir).unwrap();

    let track_path = music_dir.join("Nightcall.wav");
    write_wav(&track_path, 96_000, 24);
    let broken_path = music_dir.join("corrupt.flac");
    std::fs::write(&broken_path, b"corrupt").unwrap();

    // Add folder + scan
    let out = run_cli(&data_dir, &["library", "add", music_dir.to_str().unwrap()]);
    assert!(out.status.success(), "{:?}", String::from_utf8_lossy(&out.stderr));

    let out = run_cli(&data_dir, &["library", "scan"]);
    assert!(out.status.success());
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["folders_scanned"], 1);
    assert_eq!(report["issues_recorded"], 1);

    // Check tracks & Hi-Res detection
    let out = run_cli(&data_dir, &["library", "tracks"]);
    assert!(out.status.success());
    let tracks: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(tracks.as_array().unwrap().len(), 1);
    assert_eq!(tracks[0]["title"], "Nightcall");
    assert_eq!(tracks[0]["is_hi_res"], true);
    let track_id = tracks[0]["id"].as_str().unwrap().to_string();

    // Issues list reports the corrupt file
    let out = run_cli(&data_dir, &["library", "issues"]);
    assert!(out.status.success());
    let issues: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(issues.as_array().unwrap().len(), 1);

    // Cover returns found=false when no cover exists
    let out = run_cli(&data_dir, &["library", "cover", &track_id]);
    assert!(out.status.success());
    let cov: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(cov["found"], false);

    // Radio save & list
    let out = run_cli(&data_dir, &["radio", "save", "HiRes Only", "--hires"]);
    assert!(out.status.success());
    let out = run_cli(&data_dir, &["radio", "stations"]);
    assert!(out.status.success());
    let stations: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(stations["Saved"][0]["Name"], "HiRes Only");

    // Radio pool matches our 96kHz/24-bit WAV
    let out = run_cli(&data_dir, &["radio", "pool", "--hires"]);
    assert!(out.status.success());
    let pool: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(pool["track_count"], 1);

    // Settings update & verify
    let out = run_cli(
        &data_dir,
        &[
            "settings",
            "set",
            "--theme",
            "light",
            "--exclusive",
            "true",
            "--speed",
            "33.333",
            "--tray-icon",
            "false",
        ],
    );
    assert!(out.status.success());
    let out = run_cli(&data_dir, &["settings", "show"]);
    assert!(out.status.success());
    let s: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(s["Theme"], "light");
    assert_eq!(s["ExclusiveMode"], true);
    assert_eq!(s["RecordSpeedRpm"], 33.333);
    assert_eq!(s["TrayIcon"], false);
}

#[test]
fn cli_unhappy_paths_return_nonzero_and_json_errors() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");

    // Unknown track favorite toggle
    let out = run_cli(&data_dir, &["favorites", "toggle", "no-such-track"]);
    assert!(!out.status.success());
    let err: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert!(err["error"].as_str().unwrap().contains("not found"));

    // Backwards year range
    let out = run_cli(&data_dir, &["radio", "pool", "--years", "2000-1990"]);
    assert!(!out.status.success());
    let err: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert!(err["error"].as_str().unwrap().contains("invalid year range"));

    // Duplicate station without --replace
    let out = run_cli(&data_dir, &["radio", "save", "Dup", "--genre", "Jazz"]);
    assert!(out.status.success());
    let out = run_cli(&data_dir, &["radio", "save", "dup", "--genre", "Ambient"]);
    assert!(!out.status.success());
    let err: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert!(err["error"].as_str().unwrap().contains("already exists"));
}

#[test]
fn cli_formats_devices_and_null_playback_happy_and_unhappy() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");

    // Formats list includes lossless & lossy symphonia codecs
    let out = run_cli(&data_dir, &["formats"]);
    assert!(out.status.success());
    let fmts: Value = serde_json::from_slice(&out.stdout).unwrap();
    let arr = fmts.as_array().unwrap();
    assert!(arr.iter().any(|v| v == "flac"));
    assert!(arr.iter().any(|v| v == "wav"));

    // Devices enumeration returns a JSON array
    let out = run_cli(&data_dir, &["devices"]);
    assert!(out.status.success());
    let devs: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(devs.is_array());

    // Happy foreground playback with --null (no speakers required)
    let wav = tmp.path().join("tone.wav");
    write_wav(&wav, 44_100, 16);
    let out = run_cli(
        &data_dir,
        &["play", wav.to_str().unwrap(), "--null", "--duration", "0.15"],
    );
    assert!(out.status.success(), "{:?}", String::from_utf8_lossy(&out.stderr));
    let played: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(played["state"], "stopped");

    // Unhappy playback of missing file returns non-zero + JSON error
    let out = run_cli(&data_dir, &["play", "C:\\definitely\\missing.flac", "--null"]);
    assert!(!out.status.success());
    let err: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert!(err["error"].is_string());
}

struct ChildGuard(Option<Child>);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn wait_for_player_running(data_dir: &Path, timeout: Duration) -> Value {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let out = run_cli(data_dir, &["player", "status"]);
        if out.status.success() {
            if let Ok(v) = serde_json::from_slice::<Value>(&out.stdout) {
                if v["running"] == true {
                    return v;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("timed out waiting for live IPC server to become reachable");
}

#[test]
fn cli_live_ipc_controls_running_player_and_persists_state() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let music_dir = tmp.path().join("music").join("Nils Frahm").join("Spaces");
    std::fs::create_dir_all(&music_dir).unwrap();

    let wav1 = music_dir.join("01 An Aborted Beginning.wav");
    let wav2 = music_dir.join("02 Says.wav");
    write_wav(&wav1, 44_100, 16);
    write_wav(&wav2, 44_100, 16);

    // Prepare library before starting live server
    assert!(run_cli(&data_dir, &["library", "add", music_dir.to_str().unwrap()])
        .status
        .success());
    assert!(run_cli(&data_dir, &["library", "scan"]).status.success());

    // Before starting: player status exits 0 with running=false; control commands fail cleanly
    let out = run_cli(&data_dir, &["player", "status"]);
    assert!(out.status.success());
    let ps: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(ps["running"], false);

    for cmd in [
        &["pause"][..],
        &["next"][..],
        &["seek", "10"][..],
        &["volume", "50%"][..],
        &["eq", "on"][..],
        &["normalize", "auto"][..],
        &["quit"][..],
    ] {
        let res = run_cli(&data_dir, cmd);
        assert!(!res.status.success(), "expected failure for {cmd:?} with no player");
        let err: Value = serde_json::from_slice(&res.stderr).unwrap();
        assert!(err["error"].is_string());
    }

    // Spawn headless live IPC server using Null audio output (with --no-tray for headless tests)
    let child = Command::new(cli_bin())
        .arg("--data-dir")
        .arg(&data_dir)
        .args(["serve", "--null", "--ipc", "--no-tray"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("failed to spawn music-spin-nano serve");
    let mut guard = ChildGuard(Some(child));

    let ps = wait_for_player_running(&data_dir, Duration::from_secs(5));
    assert_eq!(ps["running"], true);
    assert!(ps["port"].as_u64().unwrap() > 0);

    // Live play replaces queue and returns immediately
    let out = run_cli(
        &data_dir,
        &["play", wav1.to_str().unwrap(), wav2.to_str().unwrap()],
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["playback"]["state"], "playing");
    assert_eq!(v["playback"]["queue_count"], 2);

    // Top-level `status` reflects live running player
    let out = run_cli(&data_dir, &["status"]);
    assert!(out.status.success());
    let st: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(st["player_running"], true);
    assert_eq!(st["live"]["playback"]["state"], "playing");

    // Pause, toggle, resume, seek (including negative relative seek), next, prev
    let v: Value = serde_json::from_slice(&run_cli(&data_dir, &["pause"]).stdout).unwrap();
    assert_eq!(v["playback"]["state"], "paused");
    let v: Value = serde_json::from_slice(&run_cli(&data_dir, &["toggle"]).stdout).unwrap();
    assert_eq!(v["playback"]["state"], "playing");
    let out = run_cli(&data_dir, &["seek", "0.3"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let out = run_cli(&data_dir, &["seek", "-0.1"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    let v: Value = serde_json::from_slice(&run_cli(&data_dir, &["next"]).stdout).unwrap();
    assert_eq!(v["playback"]["current_index"], 1);
    let v: Value = serde_json::from_slice(&run_cli(&data_dir, &["prev"]).stdout).unwrap();
    assert_eq!(v["playback"]["current_index"], 0);

    // Queue list, add, select, clear
    let q: Value = serde_json::from_slice(&run_cli(&data_dir, &["queue", "list"]).stdout).unwrap();
    assert_eq!(q["count"], 2);
    let out = run_cli(&data_dir, &["queue", "add", wav1.to_str().unwrap()]);
    assert!(out.status.success());
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["playback"]["queue_count"], 3);
    let out = run_cli(&data_dir, &["queue", "select", "2"]);
    assert!(out.status.success());
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["playback"]["current_index"], 1);

    // Volume (percent, relative negative, dB), mute, repeat, shuffle
    let v: Value =
        serde_json::from_slice(&run_cli(&data_dir, &["volume", "60%"]).stdout).unwrap();
    assert!((v["volume_pct"].as_f64().unwrap() - 60.0).abs() < 1e-6);
    let v: Value =
        serde_json::from_slice(&run_cli(&data_dir, &["volume", "-10%"]).stdout).unwrap();
    assert!((v["volume_pct"].as_f64().unwrap() - 50.0).abs() < 1e-6);
    let v: Value =
        serde_json::from_slice(&run_cli(&data_dir, &["mute", "on"]).stdout).unwrap();
    assert_eq!(v["muted"], true);
    let v: Value =
        serde_json::from_slice(&run_cli(&data_dir, &["mute", "off"]).stdout).unwrap();
    assert_eq!(v["muted"], false);
    let v: Value =
        serde_json::from_slice(&run_cli(&data_dir, &["repeat", "all"]).stdout).unwrap();
    assert_eq!(v["playback"]["repeat"], "all");
    let v: Value =
        serde_json::from_slice(&run_cli(&data_dir, &["shuffle", "on"]).stdout).unwrap();
    assert_eq!(v["playback"]["shuffle"], true);

    // ReplayGain volume levelling
    let out = run_cli(
        &data_dir,
        &["normalize", "auto", "--target", "-16", "--preamp", "-1.5"],
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["normalization"]["mode"], "auto");
    assert_eq!(v["normalization"]["target_lufs"], -16.0);
    assert_eq!(v["normalization"]["preamp_db"], -1.5);

    // 10-band Equalizer commands
    let out = run_cli(&data_dir, &["eq", "presets"]);
    assert!(out.status.success());
    let presets: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(presets.as_array().unwrap().len(), 11);

    let out = run_cli(&data_dir, &["eq", "preset", "rock"]);
    assert!(out.status.success());
    let eq: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(eq["enabled"], true);
    assert_eq!(eq["preset"], "rock");

    let out = run_cli(&data_dir, &["eq", "set", "1k", "-4.5"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let eq: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(eq["gains"][5], -4.5);

    let out = run_cli(&data_dir, &["eq", "preamp", "-2"]);
    assert!(out.status.success());
    let eq: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(eq["preamp_db"], -2.0);

    let out = run_cli(&data_dir, &["eq", "off"]);
    assert!(out.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["enabled"],
        false
    );

    // Radio start & end via live IPC
    let out = run_cli(&data_dir, &["radio", "start"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["playback"]["is_radio"],
        true
    );
    let out = run_cli(&data_dir, &["radio", "end"]);
    assert!(out.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["playback"]["is_radio"],
        false
    );

    // Unhappy live arguments return non-zero + JSON error without killing the server
    for bad in [
        &["eq", "set", "99", "0"][..],
        &["eq", "preset", "nonexistent"][..],
        &["normalize", "superloud"][..],
        &["repeat", "forever"][..],
        &["volume", "250%"][..],
        &["queue", "select", "0"][..],
    ] {
        let res = run_cli(&data_dir, bad);
        assert!(!res.status.success(), "expected error for {bad:?}");
        let err: Value = serde_json::from_slice(&res.stderr).unwrap();
        assert!(err["error"].is_string());
    }

    // Quit cleanly stops the server and deletes ipc.json
    let out = run_cli(&data_dir, &["quit"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let q: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(q["quitting"], true);

    let exit = guard.0.take().unwrap().wait().unwrap();
    assert!(exit.success());
    assert!(!data_dir.join("ipc.json").exists());

    // Settings persisted cleanly on disk
    let out = run_cli(&data_dir, &["settings", "show"]);
    assert!(out.status.success());
    let s: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(s["Repeat"], "all");
    assert_eq!(s["Shuffle"], true);
    assert_eq!(s["Normalization"], "auto");
    assert_eq!(s["NormalizationTargetLufs"], -16.0);
    assert_eq!(s["EqualizerEnabled"], false);
    assert_eq!(s["EqualizerPreampDb"], -2.0);
}

#[test]
fn cli_serve_stdin_stdout_json_lines_session_recovers_from_bad_json_and_quits_cleanly() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");

    let mut child = Command::new(cli_bin())
        .arg("--data-dir")
        .arg(&data_dir)
        .args(["serve", "--null"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn serve");

    {
        let stdin = child.stdin.as_mut().unwrap();
        writeln!(stdin, r#"{{"cmd":"ping"}}"#).unwrap();
        writeln!(stdin, r#"{{broken json"#).unwrap();
        writeln!(stdin, r#"{{"cmd":"eq","action":{{"action":"preset","name":"jazz"}}}}"#).unwrap();
        writeln!(stdin, r#"{{"cmd":"status"}}"#).unwrap();
        writeln!(stdin, r#"{{"cmd":"quit"}}"#).unwrap();
        stdin.flush().unwrap();
    }

    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    let lines: Vec<Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("each serve line must be valid JSON"))
        .collect();
    assert_eq!(lines.len(), 5, "got lines: {lines:?}");
    assert_eq!(lines[0]["ok"], true);
    assert_eq!(lines[0]["data"]["pong"], true);
    assert_eq!(lines[1]["ok"], false);
    assert_eq!(lines[1]["error_code"], "invalid_json");
    assert_eq!(lines[2]["ok"], true);
    assert_eq!(lines[2]["data"]["preset"], "jazz");
    assert_eq!(lines[3]["ok"], true);
    assert_eq!(lines[3]["data"]["equalizer"]["enabled"], true);
    assert_eq!(lines[4]["ok"], true);
    assert_eq!(lines[4]["data"]["quitting"], true);
}

#[test]
fn cli_play_auto_starts_detached_background_player_with_volume_and_quits_cleanly() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let wav = tmp.path().join("auto_start.wav");
    write_wav(&wav, 44_100, 16);

    // No player running yet
    let ps0: Value =
        serde_json::from_slice(&run_cli(&data_dir, &["player", "status"]).stdout).unwrap();
    assert_eq!(ps0["running"], false);

    // Single `play` command auto-starts detached background player at 20% volume and returns immediately
    let out = run_cli(
        &data_dir,
        &["play", wav.to_str().unwrap(), "--null", "--no-tray", "--volume", "20%"],
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let played: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(played["playback"]["state"], "playing");
    assert!((played["volume_pct"].as_f64().unwrap() - 20.0).abs() < 1e-6);

    // Follow-up command confirms background player is alive and controllable
    let ps1: Value =
        serde_json::from_slice(&run_cli(&data_dir, &["player", "status"]).stdout).unwrap();
    assert_eq!(ps1["running"], true);
    let paused: Value = serde_json::from_slice(&run_cli(&data_dir, &["pause"]).stdout).unwrap();
    assert_eq!(paused["playback"]["state"], "paused");

    // Clean shutdown removes ipc.json
    let q = run_cli(&data_dir, &["quit"]);
    assert!(q.status.success(), "{}", String::from_utf8_lossy(&q.stderr));
    let deadline = Instant::now() + Duration::from_secs(3);
    while data_dir.join("ipc.json").exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(!data_dir.join("ipc.json").exists());
}

struct McpSession {
    child: Child,
    reader: BufReader<std::process::ChildStdout>,
    next_id: u64,
}

impl McpSession {
    fn spawn(data_dir: &Path) -> Self {
        let mut child = Command::new(cli_bin())
            .arg("--data-dir")
            .arg(data_dir)
            .args(["mcp", "--null", "--no-tray"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("failed to spawn music-spin-nano mcp");
        let stdout = child.stdout.take().unwrap();
        Self {
            child,
            reader: BufReader::new(stdout),
            next_id: 1,
        }
    }

    fn send_raw(&mut self, line: &str) -> Value {
        let stdin = self.child.stdin.as_mut().unwrap();
        writeln!(stdin, "{line}").unwrap();
        stdin.flush().unwrap();
        let mut resp_line = String::new();
        self.reader.read_line(&mut resp_line).unwrap();
        serde_json::from_str(&resp_line).unwrap_or_else(|e| {
            panic!("invalid JSON from MCP server: {e}; line={resp_line:?}")
        })
    }

    fn notify(&mut self, method: &str, params: Value) {
        let stdin = self.child.stdin.as_mut().unwrap();
        let msg = json!({ "jsonrpc": "2.0", "method": method, "params": params });
        writeln!(stdin, "{}", serde_json::to_string(&msg).unwrap()).unwrap();
        stdin.flush().unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let msg = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        let resp = self.send_raw(&serde_json::to_string(&msg).unwrap());
        assert_eq!(resp["id"], id, "mismatched JSON-RPC response id: {resp:?}");
        resp
    }

    fn call_tool(&mut self, name: &str, arguments: Value) -> (bool, Value) {
        let resp = self.request(
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
        );
        assert!(
            resp.get("error").is_none(),
            "unexpected JSON-RPC protocol error for tool {name}: {resp:?}"
        );
        let result = &resp["result"];
        let is_error = result["isError"].as_bool().unwrap_or(false);
        let text = result["content"][0]["text"].as_str().unwrap();
        if is_error {
            (true, Value::String(text.to_string()))
        } else {
            let parsed: Value = serde_json::from_str(text).unwrap_or_else(|e| {
                panic!("tool {name} returned non-JSON text: {e}; text={text:?}")
            });
            (false, parsed)
        }
    }

    fn close(mut self) -> std::process::ExitStatus {
        drop(self.child.stdin.take());
        self.child.wait().unwrap()
    }
}

#[test]
fn cli_mcp_end_to_end_stdio_session_controls_library_playback_eq_norm_radio_and_quits() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let music_dir = tmp.path().join("music").join("Nils Frahm").join("Spaces");
    std::fs::create_dir_all(&music_dir).unwrap();

    let wav_hires = music_dir.join("01 Says.wav");
    let wav_std = music_dir.join("02 Hammers.wav");
    write_wav(&wav_hires, 96_000, 24);
    write_wav(&wav_std, 44_100, 16);

    assert!(run_cli(&data_dir, &["library", "add", music_dir.to_str().unwrap()])
        .status
        .success());
    assert!(run_cli(&data_dir, &["library", "scan"]).status.success());

    let mut mcp = McpSession::spawn(&data_dir);

    // 1. Handshake + notifications + ping + tools/list
    let init = mcp.request(
        "initialize",
        json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "cli-test", "version": "1.0" }
        }),
    );
    assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(init["result"]["serverInfo"]["name"], "music-spin-nano");
    mcp.notify("notifications/initialized", json!({}));

    let ping = mcp.request("ping", json!({}));
    assert_eq!(ping["result"], json!({}));

    let listed = mcp.request("tools/list", json!({}));
    assert_eq!(listed["result"]["tools"].as_array().unwrap().len(), 44);

    // 2. Read-only library tools work before any player starts
    let (err, stats) = mcp.call_tool("library_stats", json!({}));
    assert!(!err);
    assert_eq!(stats["stats"]["tracks"], 2);

    let (err, artists) = mcp.call_tool("artists", json!({ "name": "nils" }));
    assert!(!err);
    assert_eq!(artists["total"], 1);

    let (err, albums) = mcp.call_tool("albums", json!({ "hiresOnly": true }));
    assert!(!err);
    assert_eq!(albums["total"], 1);
    assert_eq!(albums["items"][0]["title"], "Spaces");

    let (err, searched) = mcp.call_tool("search", json!({ "text": "says" }));
    assert!(!err);
    assert_eq!(searched["tracks"]["total"], 1);

    let (err, tracks) = mcp.call_tool("tracks", json!({ "hiresOnly": true }));
    assert!(!err);
    assert_eq!(tracks["total"], 1);

    let (err, devs) = mcp.call_tool("devices", json!({}));
    assert!(!err);
    assert!(devs.is_array());

    // Playlists create + add + rename + export + import + remove + clear + delete via MCP
    let (err, created_pl) = mcp.call_tool("playlist_create", json!({ "name": "Focus" }));
    assert!(!err);
    assert_eq!(created_pl["name"], "Focus");
    let (err, added_pl) = mcp.call_tool("playlist_add", json!({ "name": "Focus", "album": "Spaces" }));
    assert!(!err, "playlist_add failed: {added_pl:?}");
    assert_eq!(added_pl["added"], 2);
    let (err, renamed_pl) = mcp.call_tool("playlist_rename", json!({ "name": "Focus", "newName": "Deep Focus" }));
    assert!(!err);
    assert_eq!(renamed_pl["name"], "Deep Focus");
    let (err, pls) = mcp.call_tool("playlists", json!({}));
    assert!(!err);
    assert_eq!(pls["total"], 1);
    let (err, pl_show) = mcp.call_tool("playlist_show", json!({ "name": "deep focus" }));
    assert!(!err);
    assert_eq!(pl_show["playlist"]["name"], "Deep Focus");
    assert_eq!(pl_show["tracks"].as_array().unwrap().len(), 2);

    let export_file = tmp.path().join("deep_focus.m3u8");
    let (err, exported) = mcp.call_tool(
        "playlist_export",
        json!({ "name": "Deep Focus", "file": export_file.to_str().unwrap(), "relative": true }),
    );
    assert!(!err, "playlist_export failed: {exported:?}");
    assert_eq!(exported["entries"], 2);

    let (err, imported) = mcp.call_tool(
        "playlist_import",
        json!({ "file": export_file.to_str().unwrap(), "name": "Imported Focus" }),
    );
    assert!(!err, "playlist_import failed: {imported:?}");
    assert_eq!(imported["imported_count"], 2);

    let (err, rm_pl) = mcp.call_tool("playlist_remove", json!({ "name": "Deep Focus", "position": 1 }));
    assert!(!err, "playlist_remove failed: {rm_pl:?}");
    let (err, clr_pl) = mcp.call_tool("playlist_clear", json!({ "name": "Deep Focus" }));
    assert!(!err);
    assert_eq!(clr_pl["removed"], 1);
    let (err, del_pl) = mcp.call_tool("playlist_delete", json!({ "name": "Imported Focus" }));
    assert!(!err);
    assert_eq!(del_pl["deleted"], true);

    // Idle status is not an error; pause without player returns player_not_running
    let (err, st0) = mcp.call_tool("status", json!({}));
    assert!(!err);
    assert_eq!(st0["running"], false);
    let (err, pause0) = mcp.call_tool("pause", json!({}));
    assert!(err);
    assert!(pause0.as_str().unwrap().starts_with("player_not_running:"));

    // 3. Play by album auto-starts detached player at 25% volume
    let (err, played) = mcp.call_tool(
        "play",
        json!({ "album": "Spaces", "volume": "25%" }),
    );
    assert!(!err, "play error: {played:?}");
    assert_eq!(played["player_started"], true);
    assert_eq!(played["playback"]["state"], "playing");
    assert_eq!(played["playback"]["queue_count"], 2);
    assert!((played["volume_pct"].as_f64().unwrap() - 25.0).abs() < 1e-6);

    // 4. Live transport, seek, queue, volume, repeat, shuffle
    let (err, st1) = mcp.call_tool("status", json!({}));
    assert!(!err);
    assert_eq!(st1["running"], true);

    let (err, q) = mcp.call_tool("queue", json!({ "offset": 0, "limit": 1 }));
    assert!(!err);
    assert_eq!(q["total"], 2);
    assert_eq!(q["count"], 1);

    let (err, paused) = mcp.call_tool("pause", json!({}));
    assert!(!err);
    assert_eq!(paused["playback"]["state"], "paused");

    let (err, resumed) = mcp.call_tool("resume", json!({}));
    assert!(!err);
    assert_eq!(resumed["playback"]["state"], "playing");

    let (err, toggled) = mcp.call_tool("toggle", json!({}));
    assert!(!err);
    assert_eq!(toggled["playback"]["state"], "paused");

    let (err, seeked) = mcp.call_tool("seek", json!({ "position": "0.3" }));
    assert!(!err, "seek failed: {seeked:?}");
    let (err, seeked_rel) = mcp.call_tool("seek", json!({ "position": "-0.1" }));
    assert!(!err, "rel seek failed: {seeked_rel:?}");

    let (err, next_st) = mcp.call_tool("next", json!({}));
    assert!(!err);
    assert_eq!(next_st["playback"]["current_index"], 1);

    let (err, prev_st) = mcp.call_tool("previous", json!({}));
    assert!(!err);
    assert_eq!(prev_st["playback"]["current_index"], 0);

    let (err, added) = mcp.call_tool(
        "queue_add",
        json!({ "files": [wav_std.to_str().unwrap()], "position": "next" }),
    );
    assert!(!err);
    assert_eq!(added["playback"]["queue_count"], 3);

    // Move item 2 -> 1 and remove item 2 via MCP
    let (err, moved) = mcp.call_tool("queue_move", json!({ "from": 2, "to": 1 }));
    assert!(!err, "queue_move failed: {moved:?}");
    let (err, removed) = mcp.call_tool("queue_remove", json!({ "index": 2 }));
    assert!(!err, "queue_remove failed: {removed:?}");
    assert_eq!(removed["playback"]["queue_count"], 2);

    // Removing active track (index 0) returns structured error
    let (err, bad_rm) = mcp.call_tool("queue_remove", json!({ "index": 0 }));
    assert!(err);
    assert!(bad_rm.as_str().unwrap().starts_with("usage:"));

    let (err, sel) = mcp.call_tool("queue_select", json!({ "position": 2 }));
    assert!(!err);
    assert_eq!(sel["playback"]["current_index"], 1);

    let (err, vol) = mcp.call_tool("volume", json!({ "level": "+15%" }));
    assert!(!err);
    assert!((vol["volume_pct"].as_f64().unwrap() - 40.0).abs() < 1e-6);
    let (err, muted) = mcp.call_tool("volume", json!({ "muted": true }));
    assert!(!err);
    assert_eq!(muted["muted"], true);
    let (err, unmuted) = mcp.call_tool("volume", json!({ "muted": false }));
    assert!(!err);
    assert_eq!(unmuted["muted"], false);

    let (err, rep) = mcp.call_tool("repeat", json!({ "mode": "all" }));
    assert!(!err);
    assert_eq!(rep["playback"]["repeat"], "all");

    let (err, shuf) = mcp.call_tool("shuffle", json!({ "mode": "on" }));
    assert!(!err);
    assert_eq!(shuf["playback"]["shuffle"], true);
    let (err, shuf_off) = mcp.call_tool("shuffle", json!({ "mode": "off" }));
    assert!(!err);
    assert_eq!(shuf_off["playback"]["shuffle"], false);

    // 5. Normalization & 10-band Equalizer
    let (err, norm) = mcp.call_tool(
        "normalize",
        json!({ "mode": "auto", "target": -16.0, "preamp": 1.5 }),
    );
    assert!(!err);
    assert_eq!(norm["normalization"]["mode"], "auto");
    assert_eq!(norm["normalization"]["target_lufs"], -16.0);
    assert_eq!(norm["normalization"]["preamp_db"], 1.5);

    let (err, eq) = mcp.call_tool("equalizer", json!({ "preset": "rock" }));
    assert!(!err);
    assert_eq!(eq["enabled"], true);
    assert_eq!(eq["preset"], "rock");

    let (err, eq_band) = mcp.call_tool(
        "equalizer",
        json!({ "band": "1k", "gain": -4.5, "preamp": -2.0 }),
    );
    assert!(!err);
    assert_eq!(eq_band["gains"][5], -4.5);
    assert_eq!(eq_band["preamp_db"], -2.0);

    let (err, eq_off) = mcp.call_tool("equalizer", json!({ "enabled": false }));
    assert!(!err);
    assert_eq!(eq_off["enabled"], false);

    // 6. Favorites toggle on current track
    let (err, fav_on) = mcp.call_tool("favorite_toggle", json!({ "current": true }));
    assert!(!err, "favorite_toggle failed: {fav_on:?}");
    assert_eq!(fav_on["favorite"], true);
    let (err, fav_list) = mcp.call_tool("favorites", json!({}));
    assert!(!err);
    assert_eq!(fav_list["total"], 1);
    let (err, fav_off) = mcp.call_tool("favorite_toggle", json!({ "current": true }));
    assert!(!err);
    assert_eq!(fav_off["favorite"], false);

    // 7. Radio save, list, start from saved station, end
    let (err, saved_st) = mcp.call_tool("radio_save", json!({ "name": "HiRes Mix", "hires": true }));
    assert!(!err);
    assert_eq!(saved_st["name"], "HiRes Mix");
    let (err, stations) = mcp.call_tool("radio_stations", json!({}));
    assert!(!err);
    assert_eq!(stations["Saved"][0]["Name"], "HiRes Mix");
    let (err, r_start) = mcp.call_tool("radio", json!({ "station": "HiRes Mix" }));
    assert!(!err, "radio failed: {r_start:?}");
    assert_eq!(r_start["playback"]["is_radio"], true);
    let (err, r_end) = mcp.call_tool("radio_end", json!({}));
    assert!(!err);
    assert_eq!(r_end["playback"]["is_radio"], false);
    let (err, r_del) = mcp.call_tool("radio_delete", json!({ "name": "HiRes Mix" }));
    assert!(!err);
    assert_eq!(r_del["deleted"], true);

    // 8. Unhappy tool & JSON-RPC errors recover cleanly without crashing session
    let parse_err = mcp.send_raw("{bad json");
    assert_eq!(parse_err["error"]["code"], -32700);
    let unknown_method = mcp.request("no/such/method", json!({}));
    assert_eq!(unknown_method["error"]["code"], -32601);
    let unknown_tool = mcp.request("tools/call", json!({ "name": "bogus", "arguments": {} }));
    assert_eq!(unknown_tool["error"]["code"], -32602);

    let (err, msg) = mcp.call_tool("play", json!({ "album": "Spaces", "favorites": true }));
    assert!(err);
    assert!(msg.as_str().unwrap().starts_with("usage:"));

    let (err, msg) = mcp.call_tool("equalizer", json!({ "band": "1k" }));
    assert!(err);
    assert!(msg.as_str().unwrap().starts_with("usage:"));

    let (err, msg) = mcp.call_tool("queue_select", json!({ "position": 0 }));
    assert!(err);
    assert!(msg.as_str().unwrap().starts_with("usage:"));

    let (err, msg) = mcp.call_tool("play", json!({ "files": ["C:\\no\\such\\file.flac"] }));
    assert!(err);
    assert!(msg.as_str().unwrap().starts_with("not_found:"));

    // 9. Clear queue, stop, quit_player -> clean shutdown & ipc.json removed
    let (err, cleared) = mcp.call_tool("queue_clear", json!({}));
    assert!(!err);
    assert_eq!(cleared["playback"]["queue_count"], 0);

    let (err, quit) = mcp.call_tool("quit_player", json!({}));
    assert!(!err);
    assert_eq!(quit["stopped"], true);

    assert!(mcp.close().success());
    let deadline = Instant::now() + Duration::from_secs(3);
    while data_dir.join("ipc.json").exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(!data_dir.join("ipc.json").exists());
}

#[test]
fn cli_mcp_player_survives_mcp_disconnect_and_next_mcp_session_takes_over() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let wav = tmp.path().join("persist.wav");
    write_wav(&wav, 44_100, 16);

    // Session 1 starts playback at 35% volume and disconnects WITHOUT calling quit_player
    {
        let mut mcp1 = McpSession::spawn(&data_dir);
        let (err, played) = mcp1.call_tool(
            "play",
            json!({ "files": [wav.to_str().unwrap()], "volume": "35%" }),
        );
        assert!(!err, "{played:?}");
        assert_eq!(played["player_started"], true);
        assert_eq!(played["playback"]["state"], "playing");
        assert!(mcp1.close().success());
    }

    // Player MUST still be alive after MCP client 1 exited
    let ps: Value =
        serde_json::from_slice(&run_cli(&data_dir, &["player", "status"]).stdout).unwrap();
    assert_eq!(ps["running"], true);

    // Session 2 attaches seamlessly to the already-running player, adjusts volume, pauses, and quits
    {
        let mut mcp2 = McpSession::spawn(&data_dir);
        let (err, st) = mcp2.call_tool("status", json!({}));
        assert!(!err);
        assert_eq!(st["running"], true);
        assert!((st["status"]["volume_pct"].as_f64().unwrap() - 35.0).abs() < 1e-6);

        let (err, vol) = mcp2.call_tool("volume", json!({ "level": "70%" }));
        assert!(!err);
        assert!((vol["volume_pct"].as_f64().unwrap() - 70.0).abs() < 1e-6);

        let (err, paused) = mcp2.call_tool("pause", json!({}));
        assert!(!err);
        assert_eq!(paused["playback"]["state"], "paused");

        let (err, quit) = mcp2.call_tool("quit_player", json!({}));
        assert!(!err);
        assert_eq!(quit["stopped"], true);
        assert!(mcp2.close().success());
    }

    let deadline = Instant::now() + Duration::from_secs(3);
    while data_dir.join("ipc.json").exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(!data_dir.join("ipc.json").exists());
}

#[test]
fn cli_queue_persistence_and_editing_roundtrip_across_restarts() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let wav1 = tmp.path().join("alpha.wav");
    let wav2 = tmp.path().join("beta.wav");
    let wav3 = tmp.path().join("gamma.wav");
    write_wav(&wav1, 44_100, 16);
    write_wav(&wav2, 44_100, 16);
    write_wav(&wav3, 44_100, 16);

    // Start playback of [alpha, beta] at index 0
    let out = run_cli(
        &data_dir,
        &[
            "play",
            wav1.to_str().unwrap(),
            wav2.to_str().unwrap(),
            "--null",
            "--no-tray",
        ],
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    // Insert gamma as Play Next -> [alpha, gamma, beta]
    let out = run_cli(
        &data_dir,
        &["queue", "add", "--next", wav3.to_str().unwrap()],
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let q: Value = serde_json::from_slice(&run_cli(&data_dir, &["queue", "list"]).stdout).unwrap();
    let titles: Vec<&str> = q["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["title"].as_str().unwrap())
        .collect();
    assert_eq!(titles, vec!["alpha", "gamma", "beta"]);

    // Move beta (pos 3) -> pos 2 -> [alpha, beta, gamma], then remove gamma (pos 3)
    assert!(run_cli(&data_dir, &["queue", "move", "3", "2"]).status.success());
    assert!(run_cli(&data_dir, &["queue", "remove", "3"]).status.success());

    // Cannot remove currently playing track (pos 1)
    assert!(!run_cli(&data_dir, &["queue", "remove", "1"]).status.success());

    // Seek and quit -> queue.json persists [alpha, beta] and position
    assert!(run_cli(&data_dir, &["seek", "0.35"]).status.success());
    assert!(run_cli(&data_dir, &["quit"]).status.success());
    let deadline = Instant::now() + Duration::from_secs(3);
    while data_dir.join("ipc.json").exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(data_dir.join("queue.json").exists());

    // `resume --null --no-tray` auto-starts a new background player and restores saved queue.json!
    let resumed = run_cli(&data_dir, &["resume", "--null", "--no-tray"]);
    assert!(resumed.status.success(), "{}", String::from_utf8_lossy(&resumed.stderr));
    let st: Value = serde_json::from_slice(&resumed.stdout).unwrap();
    assert_eq!(st["playback"]["state"], "playing");
    assert_eq!(st["playback"]["queue_count"], 2);
    assert_eq!(st["playback"]["current_index"], 0);

    // Clean up background player
    assert!(run_cli(&data_dir, &["quit"]).status.success());
    let deadline = Instant::now() + Duration::from_secs(3);
    while data_dir.join("ipc.json").exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(!data_dir.join("ipc.json").exists());
}

fn write_sine_wav(path: &Path, sample_rate: u32, freq_hz: f32, amplitude: f32, duration_secs: f32) {
    let channels: u16 = 2;
    let bits: u16 = 16;
    let frames = (sample_rate as f32 * duration_secs) as u32;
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
    for i in 0..frames {
        let t = i as f32 / sample_rate as f32;
        let sample = (2.0 * std::f32::consts::PI * freq_hz * t).sin() * amplitude;
        let q = (sample.clamp(-1.0, 1.0) * 32767.0) as i16;
        let bytes = q.to_le_bytes();
        buf.extend_from_slice(&bytes);
        buf.extend_from_slice(&bytes);
    }
    std::fs::write(path, buf).unwrap();
}

#[test]
fn cli_library_analyze_measures_loudness_and_persists_replaygain() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let music_dir = tmp.path().join("music");
    std::fs::create_dir_all(&music_dir).unwrap();

    let sine_wav = music_dir.join("tone.wav");
    let silent_wav = music_dir.join("silence.wav");
    write_sine_wav(&sine_wav, 48_000, 1_000.0, 0.25, 1.5);
    write_wav(&silent_wav, 48_000, 16);

    assert!(run_cli(&data_dir, &["library", "add", music_dir.to_str().unwrap()]).status.success());
    assert!(run_cli(&data_dir, &["library", "scan"]).status.success());

    // Initially neither WAV has ReplayGain tags
    let tracks_before: Value =
        serde_json::from_slice(&run_cli(&data_dir, &["library", "tracks"]).stdout).unwrap();
    assert_eq!(tracks_before.as_array().unwrap().len(), 2);
    for t in tracks_before.as_array().unwrap() {
        assert!(t["replaygain_track_gain"].is_null());
    }

    // Analyze computes EBU R128 loudness for the audible sine and skips the pure silence
    let out = run_cli(&data_dir, &["library", "analyze"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["candidates"], 2);
    assert_eq!(report["analyzed"], 1);
    assert_eq!(report["failed"], 1);

    // Persisted gain & peak are visible on the tone track
    let tracks_after: Value =
        serde_json::from_slice(&run_cli(&data_dir, &["library", "tracks"]).stdout).unwrap();
    let tone = tracks_after
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["title"] == "tone")
        .expect("tone track missing");
    let gain = tone["replaygain_track_gain"].as_f64().expect("gain should be measured");
    let peak = tone["replaygain_track_peak"].as_f64().expect("peak should be measured");
    assert!(gain.is_finite() && gain.abs() < 20.0, "unexpected gain {gain}");
    assert!((peak - 0.25).abs() < 0.02, "unexpected peak {peak}");

    // Second pass only sees the remaining unmeasured silent track
    let out2 = run_cli(&data_dir, &["library", "analyze"]);
    assert!(out2.status.success());
    let report2: Value = serde_json::from_slice(&out2.stdout).unwrap();
    assert_eq!(report2["candidates"], 1);
    assert_eq!(report2["analyzed"], 0);
}

#[test]
fn cli_and_mcp_custom_user_eq_presets_roundtrip_and_builtin_protection() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let wav = tmp.path().join("eq_test.wav");
    write_wav(&wav, 44_100, 16);

    // Start live player so CLI & MCP EQ commands operate through IPC and persist to settings.json
    let started = run_cli(&data_dir, &["play", wav.to_str().unwrap(), "--null", "--no-tray"]);
    assert!(started.status.success(), "{}", String::from_utf8_lossy(&started.stderr));

    // Configure custom curve and save as user preset via CLI
    assert!(run_cli(&data_dir, &["eq", "on"]).status.success());
    assert!(run_cli(&data_dir, &["eq", "set", "1", "6.0"]).status.success());
    assert!(run_cli(&data_dir, &["eq", "set", "10", "-4.0"]).status.success());
    let saved = run_cli(&data_dir, &["eq", "save-preset", "Late Night"]);
    assert!(saved.status.success(), "{}", String::from_utf8_lossy(&saved.stderr));

    // Reset to flat, then recall the custom preset (case-insensitive)
    assert!(run_cli(&data_dir, &["eq", "flat"]).status.success());
    let applied = run_cli(&data_dir, &["eq", "preset", "late night"]);
    assert!(applied.status.success(), "{}", String::from_utf8_lossy(&applied.stderr));
    let eq_val: Value = serde_json::from_slice(&applied.stdout).unwrap();
    assert_eq!(eq_val["gains"][0], 6.0);
    assert_eq!(eq_val["gains"][9], -4.0);
    assert!(eq_val["user_presets"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v.as_str() == Some("late-night")));

    // Built-in preset names cannot be overwritten or deleted
    assert!(!run_cli(&data_dir, &["eq", "save-preset", "rock"]).status.success());
    assert!(!run_cli(&data_dir, &["eq", "delete-preset", "rock"]).status.success());
    assert!(!run_cli(&data_dir, &["eq", "delete-preset", "NoSuchPreset"]).status.success());

    // Delete custom preset cleanly
    assert!(run_cli(&data_dir, &["eq", "delete-preset", "Late Night"]).status.success());
    assert!(!run_cli(&data_dir, &["eq", "preset", "Late Night"]).status.success());

    // MCP custom preset save / recall / delete + built-in rejection
    let mut mcp = McpSession::spawn(&data_dir);
    let (err, _) = mcp.call_tool("equalizer", json!({ "band": "31.25", "gain": 5.5 }));
    assert!(!err);
    let (err, saved_mcp) = mcp.call_tool("equalizer", json!({ "save": "Warm Studio" }));
    assert!(!err, "{saved_mcp:?}");
    assert!(saved_mcp["user_presets"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v.as_str() == Some("warm-studio")));

    let (err, _) = mcp.call_tool("equalizer", json!({ "preset": "flat" }));
    assert!(!err);
    let (err, recalled) = mcp.call_tool("equalizer", json!({ "preset": "Warm Studio" }));
    assert!(!err, "{recalled:?}");
    assert_eq!(recalled["gains"][0], 5.5);

    let (err, _) = mcp.call_tool("equalizer", json!({ "save": "rock" }));
    assert!(err);

    let (err, deleted) = mcp.call_tool("equalizer", json!({ "delete": "Warm Studio" }));
    assert!(!err, "{deleted:?}");
    assert!(deleted["user_presets"].as_array().unwrap().is_empty());

    let (err, quit) = mcp.call_tool("quit_player", json!({}));
    assert!(!err, "{quit:?}");
    assert!(mcp.close().success());

    let deadline = Instant::now() + Duration::from_secs(3);
    while data_dir.join("ipc.json").exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(!data_dir.join("ipc.json").exists());
}

#[test]
fn cli_serve_idle_timeout_exits_cleanly_and_removes_ipc_file() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();

    let mut child = Command::new(cli_bin())
        .arg("--data-dir")
        .arg(&data_dir)
        .args(["serve", "--null", "--ipc", "--no-tray", "--idle-timeout", "1"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("failed to spawn serve --idle-timeout");

    // Wait for IPC server to come up
    let start_deadline = Instant::now() + Duration::from_secs(5);
    while !data_dir.join("ipc.json").exists() && Instant::now() < start_deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(data_dir.join("ipc.json").exists(), "serve did not create ipc.json");

    // Wait for automatic idle shutdown (~1s timeout + margin)
    let exit_deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(st) = child.try_wait().unwrap() {
            break st;
        }
        assert!(Instant::now() < exit_deadline, "serve did not auto-exit after idle timeout");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(status.success(), "serve exited with non-zero status: {status}");
    assert!(!data_dir.join("ipc.json").exists(), "ipc.json was not cleaned up on idle exit");
}

#[test]
fn cli_version_flag_matches_workspace_package_version() {
    let out = Command::new(cli_bin())
        .arg("--version")
        .output()
        .expect("failed to run --version");
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        stdout.trim(),
        format!("music-spin-nano {}", env!("CARGO_PKG_VERSION"))
    );
}
