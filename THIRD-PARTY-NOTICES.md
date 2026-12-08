# Third-party notices

MusicSpinNano itself is licensed under the GNU GPL, version 3 or later (see `LICENSE`). Release builds include the components below.

| Component | License | How it ships |
| --- | --- | --- |
| [Slint](https://slint.dev) 1.19 (`slint`, `slint-build`, `i-slint-*`, `resvg`, `usvg`) | GPL-3.0-only (or Slint Royalty-free / Commercial) | Compiled into `musicspin-nano` (desktop UI and system tray) |
| [Symphonia](https://github.com/pdeljanov/Symphonia) 0.5 | MPL-2.0 | Compiled into `musicspin-nano` and `music-spin-nano` (audio decoding) |
| [Inter](https://rsms.me/inter/) font (Regular, Medium, SemiBold, Bold) | SIL Open Font License 1.1 (`assets/fonts/LICENSE.txt`) | Embedded in `musicspin-nano` |
| [SQLite](https://sqlite.org) via [rusqlite](https://github.com/rusqlite/rusqlite) 0.32 | Public Domain / MIT | Compiled into `musicspin-nano` and `music-spin-nano` (local library database) |
| [CPAL](https://github.com/RustAudio/cpal) 0.15 | Apache-2.0 | Compiled into `musicspin-nano` and `music-spin-nano` (cross-platform audio output) |
| [wasapi](https://github.com/HEnquist/wasapi-rs) 0.16 | MIT | Compiled into Windows builds (WASAPI Shared & Exclusive output) |
| [rubato](https://github.com/HEnquist/rubato) 0.16 | MIT | Compiled into `musicspin-nano` and `music-spin-nano` (sinc sample-rate conversion) |
| [lofty](https://github.com/Serial-ATA/lofty-rs) 0.22 | MIT OR Apache-2.0 | Compiled into `musicspin-nano` and `music-spin-nano` (audio metadata & artwork) |
| [souvlaki](https://github.com/Sinono3/souvlaki) 0.8 | MIT | Compiled into `musicspin-nano` and `music-spin-nano` (Windows SMTC, macOS Now Playing, Linux MPRIS) |
| [notify](https://github.com/notify-rs/notify) 8 | CC0-1.0 | Compiled into `musicspin-nano` (live library folder watcher) |
| [image](https://github.com/image-rs/image) 0.25 | MIT OR Apache-2.0 | Compiled into `musicspin-nano` and `music-spin-nano` (cover art decoding & caching) |
| [rfd](https://github.com/PolyMeilex/rfd) 0.15 | MIT | Compiled into `musicspin-nano` (native file and folder dialogs) |
| [clap](https://github.com/clap-rs/clap) 4 | MIT OR Apache-2.0 | Compiled into `music-spin-nano` (command-line parser) |
| [serde](https://serde.rs) / [serde_json](https://github.com/serde-rs/json) 1 | MIT OR Apache-2.0 | Compiled into `musicspin-nano` and `music-spin-nano` (settings, IPC, MCP) |
| [chrono](https://github.com/chronotope/chrono) 0.4, [directories](https://github.com/dirs-dev/directories-rs) 6, [rand](https://github.com/rust-random/rand) 0.9, [thiserror](https://github.com/dtolnay/thiserror) 2, [uuid](https://github.com/uuid-rs/uuid) 1, [walkdir](https://github.com/BurntSushi/walkdir) 2 | MIT OR Apache-2.0 (walkdir: Unlicense/MIT) | Compiled into `musicspin-nano` and `music-spin-nano` |

## Licensing notes

- **Slint:** Slint 1.19 is dual-licensed under `GPL-3.0-only`, the Slint Royalty-Free Desktop License, and commercial terms. MusicSpinNano's own source code is licensed under `GPL-3.0-or-later`; combined binaries linked with Slint under its open-source license are distributed under `GPL-3.0-only`.
- **Symphonia (`MPL-2.0`):** Mozilla Public License 2.0 is compatible with GNU GPL v3.
- **Inter (`OFL-1.1`):** The bundled Inter font files remain under the SIL Open Font License 1.1; the full license text is included in `assets/fonts/LICENSE.txt`.
