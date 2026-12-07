use std::io::Write;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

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
