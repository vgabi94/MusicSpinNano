use std::path::Path;
use std::process::Command;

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
        &["settings", "set", "--theme", "light", "--exclusive", "true", "--speed", "33.333"],
    );
    assert!(out.status.success());
    let out = run_cli(&data_dir, &["settings", "show"]);
    assert!(out.status.success());
    let s: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(s["Theme"], "light");
    assert_eq!(s["ExclusiveMode"], true);
    assert_eq!(s["RecordSpeedRpm"], 33.333);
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
