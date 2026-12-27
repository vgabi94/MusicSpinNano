# Agent Instructions

## Build & Test Rules (Release Only)

This repository builds **release-only** with **no debug info, no `.pdb` files, and no incremental cache**.

- **Always pass `--release`** on every Cargo command (`build`, `test`, `run`, `check`, `clippy`, examples) so all artifacts stay in `target/release` and never create a duplicate `target/debug` directory:
  - `cargo build --workspace --release` (or `cargo br --workspace`)
  - `cargo test --workspace --release` (or `cargo tr --workspace`)
  - `cargo run --release -p musicspin-app` (or `cargo rr -p musicspin-app`)
  - `cargo check --workspace --release`
- **Never run debug Cargo commands** (e.g. `cargo build`, `cargo test`, `cargo run` without `--release`).
- **Keep debug info, PDBs, and incremental compilation disabled:**
  - Preserve `debug = false`, `incremental = false`, and `strip = "symbols"` in `Cargo.toml` profiles (`[profile.release]`, `[profile.dev]`, and their `build-override` sections).
  - Preserve `rustflags = ["-C", "link-arg=/DEBUG:NONE"]` under `[target.'cfg(target_env = "msvc")']` in `.cargo/config.toml` so Windows MSVC builds never emit `.pdb` files.

## Workspace Layout

- `crates/musicspin-core` (`musicspin_core`) — audio engine, DSP, SQLite library, IPC, playlists, radio, skins, updater
- `crates/musicspin-app` (`musicspin-nano`) — Slint desktop GUI and `--tray` companion
- `crates/musicspin-cli` (`music-spin-nano`) — CLI, headless `serve` daemon, and stdio MCP server
