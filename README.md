# MusicSpinNano

[![CI status](https://github.com/vgabi94/MusicSpinNano/actions/workflows/ci.yml/badge.svg)](https://github.com/vgabi94/MusicSpinNano/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/vgabi94/MusicSpinNano?label=release)](https://github.com/vgabi94/MusicSpinNano/releases)
[![License: GPL-3.0-or-later](https://img.shields.io/badge/license-GPL--3.0--or--later-blue)](#license)
[![Windows, macOS and Linux](https://img.shields.io/badge/platform-Windows%20%7C%20macOS%20%7C%20Linux-555555)](#build--test)

**MusicSpinNano** is a lightweight, offline, hi-res local music player written in Rust with a [Slint](https://slint.dev) desktop UI (`musicspin-nano`), a full command-line interface (`music-spin-nano`), and a built-in stdio [Model Context Protocol (MCP)](https://modelcontextprotocol.io) server (`music-spin-nano mcp`) for AI agents.

Every interface shares the same SQLite library, settings, queue, and live playback session. Start an album from your terminal or an AI agent, control it from OS media keys or the system tray, and seamlessly take over in the desktop turntable window (or vice versa).

---

## Screenshots

<p align="center">
  <img src="docs/screenshots/player-dark-queue.png" alt="MusicSpinNano dark theme with rotating full-disc cover art and Queue panel" width="560" />
</p>

| Albums & CNC Aluminium CD Skin | Light Theme · Offline Radio & Jewel Case |
| :---: | :---: |
| <img src="docs/screenshots/player-dark-albums-skin.png" alt="Albums library view with CNC Aluminium SVG CD player skin" width="420" /> | <img src="docs/screenshots/player-light-radio-jewel.png" alt="Light theme with Hybrid Offline Radio builder and built-in Jewel case" width="420" /> |

| 10-Band Graphic Equalizer | Compact Mode · Titanium & Brass Skin |
| :---: | :---: |
| <img src="docs/screenshots/player-dark-equalizer.png" alt="10-band graphic equalizer overlay with automatic headroom" width="420" /> | <img src="docs/screenshots/player-compact-skin.png" alt="Compact mini-player mode with Titanium and Brass CD player skin" height="287" /> |

---

## Highlights

### Audio & Playback
- **Pure-Rust hi-res audio engine:** Symphonia decoding (`FLAC`, `ALAC`, `WAV`, `AIFF`, `MP3`, `AAC`, `Ogg Vorbis`, `Opus`, etc.), native sample-rate & bit-depth output (`16-bit`, `24-bit`, `32-bit float`) with WASAPI Exclusive / Shared support on Windows and CPAL on macOS & Linux, high-quality sinc resampling (`rubato`), and TPDF dithering.
- **Gapless playback & in-place seeking:** Back-to-back matching-format tracks transition seamlessly without reopening the audio device.
- **10-band graphic equalizer:** ISO octave bands (`31.25 Hz` to `16 kHz`), built-in presets plus custom user presets, automatic clip-safe headroom, and bit-exact bypass when off or flat.
- **Volume levelling (ReplayGain / EBU R128):** Off by default. Supports `auto` (album gain for sequential albums, track gain for shuffle/radio), `track`, and `album` modes, reads embedded tags, and computes ITU-R BS.1770-4 / EBU R128 loudness in the background or on demand via `library analyze`.

### Desktop UI & OS Integration
- **Rotating disc, Jewel case & portable SVG CD player skins:** Full-disc album cover mode, a stationary built-in **Jewel case** visual, and a portable folder-based SVG skin system (bundled `skins/`, custom `.usrdata/skins/`) shipping with 5 CD player skins (`Graphite Square`, `CNC Aluminium`, `Rounded Clamshell`, `Frosted Ice`, `Titanium & Brass`), direct `1` to `500 RPM` spin speed with DC spindle inertia & rotational motion blur, dynamic WCAG-contrast-checked accent colors from cover art, and dark & light themes.
- **Library, Playlists & Hybrid Offline Radio:** Read-only local folder indexing with optional live folder watching, album and playlist drill-down tracklists, favorites, persistent playlists with `M3U`/`M3U8`/`PLS` import & export, persistent queue (`queue.json`) with Play Next / reorder / remove, and a Hybrid Offline Radio builder with live library autocomplete, include/exclude filter chips, facet pickers, saved stations, and recent station history.
- **OS Media Keys & Tray:** Native Windows SMTC, macOS Now Playing, and Linux MPRIS media controls (`souvlaki`), plus a lightweight software-rendered system tray icon (`musicspin-nano --tray`).

### CLI, Shared Player & MCP Server
- **Single live session:** Starting playback from the CLI or MCP spawns a detached background player (with optional system tray and configurable `--idle-timeout`, default 30 minutes). Opening the desktop app automatically hands over the running queue and position.
- **Built-in MCP server:** `music-spin-nano mcp` exposes 44 JSON-RPC 2.0 tools over stdio for library search, playback, queue editing, playlists, radio, equalizer, normalization, and settings.

---

## Workspace Layout

| Crate | Binary / Library | Description |
| --- | --- | --- |
| `crates/musicspin-core` | `musicspin_core` | Audio engine, DSP (EQ, ReplayGain, EBU R128), SQLite library, cover/accent extraction, playlists, radio, IPC, OS media controls |
| `crates/musicspin-app` | `musicspin-nano` | Slint desktop GUI + lightweight `--tray` companion process |
| `crates/musicspin-cli` | `music-spin-nano` | CLI, headless `serve` daemon, and stdio MCP server |

---

## Build & Test

Requires a recent stable Rust toolchain (edition 2024).

```bash
# Run the full test suite (unit + cross-process CLI & MCP integration tests)
cargo test --workspace

# Build debug binaries
cargo build --workspace

# Build optimized release binaries (LTO, stripped, no console window for GUI on Windows)
cargo build --workspace --release

# Launch the desktop app
cargo run --release -p musicspin-app
```

Release binaries are written to:
- `target/release/musicspin-nano` (`.exe` on Windows)
- `target/release/music-spin-nano` (`.exe` on Windows)

---

## Portable Mode, Data Directory & Skins

MusicSpinNano is **portable by default** and never writes to OS application data folders (`%APPDATA%`, `%LOCALAPPDATA%`, `~/.config`, or `~/Library`). All user data (`library.db`, `settings.json`, `stations.json`, `queue.json`, `covers/`, `skins/`, `ipc.json`) lives strictly inside the data directory:

1. `--data-dir <path>` CLI flag (optional override)
2. `MUSICSPIN_NANO_DATA_DIR` environment variable (optional override)
3. **Default portable directory:** `<exe_dir>/.usrdata` alongside `musicspin-nano` and `music-spin-nano`

Bundled stock SVG CD player skins ship in `<exe_dir>/skins/` (app-owned and replaced on update). Place custom SVG skins and overrides in `<data_dir>/skins/<skin-id>/` (`.usrdata/skins/<skin-id>/` in default portable mode; `skin.json` + `base.svg`, optional `sheen.svg` and `lid.svg`). Custom skins in `.usrdata/skins/` are preserved across updates and override bundled skins with the same `id`. See [skins/README.md](skins/README.md) for the manifest format and live reload workflow.

---

## CLI Quick Reference

Add `--json` to any command for structured JSON output.

```bash
# Library management
music-spin-nano library add "D:\Music"
music-spin-nano library scan
music-spin-nano library analyze          # Measure EBU R128 loudness for untagged tracks
music-spin-nano search "daft punk"

# Playback & queue (auto-starts detached background player + tray)
music-spin-nano play --album "Discovery" --volume 50%
music-spin-nano status
music-spin-nano pause
music-spin-nano resume                   # Restores saved queue.json if player is stopped
music-spin-nano next
music-spin-nano seek +15s
music-spin-nano queue add --next <track-id-or-path>
music-spin-nano queue move 3 2
music-spin-nano queue remove 3
music-spin-nano quit

# Equalizer & volume levelling
music-spin-nano eq preset rock
music-spin-nano eq set 1k +3.5
music-spin-nano eq save-preset "Late Night"
music-spin-nano normalize --mode auto --target -18

# Playlists & Radio
music-spin-nano playlist create "Focus"
music-spin-nano playlist import "focus.m3u8" --name "Focus"
music-spin-nano playlist export "Focus" "focus-out.m3u8"
music-spin-nano radio save "Hi-Res Jazz" --genre jazz --hires
music-spin-nano radio start --station "Hi-Res Jazz"

# Headless daemon (e.g. for custom automation or tests)
music-spin-nano serve --ipc --idle-timeout 1800
```

---

## MCP Configuration for AI Agents

Point any MCP-compatible client at `music-spin-nano` with the `mcp` subcommand:

### Claude Desktop / Cursor (`mcpServers`)

```json
{
  "mcpServers": {
    "musicspin-nano": {
      "command": "D:\\path\\to\\music-spin-nano.exe",
      "args": ["mcp"]
    }
  }
}
```

### Claude Code

```bash
claude mcp add musicspin-nano -- /path/to/music-spin-nano mcp
```

Pass `--data-dir <path>` before `mcp` (or set `MUSICSPIN_NANO_DATA_DIR`) to target a specific library directory.

---

## License

Copyright (C) 2026 Gabriel-Eugen Vaduva.

MusicSpinNano is licensed under the **GNU General Public License v3.0 or later** (`GPL-3.0-or-later`). Combined binaries linked against Slint under its open-source license are distributed under `GPL-3.0-only`.

- [LICENSE](LICENSE): GNU GPL v3 text
- [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md): Bundled crates, fonts, and license notes
