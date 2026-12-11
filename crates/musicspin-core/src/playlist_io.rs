use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::db::{LibraryDb, PlaylistSummary, TrackRecord};
use crate::ipc::resolve_targets;
use crate::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PlaylistFormat {
    M3u8,
    M3u,
    Pls,
}

impl PlaylistFormat {
    pub fn parse(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "m3u8" => Ok(Self::M3u8),
            "m3u" => Ok(Self::M3u),
            "pls" => Ok(Self::Pls),
            _ => Err(Error::InvalidArgument(format!(
                "unsupported playlist format '{s}' (expected m3u8, m3u, or pls)"
            ))),
        }
    }

    pub fn from_path(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        match ext.as_str() {
            "m3u8" => Some(Self::M3u8),
            "m3u" => Some(Self::M3u),
            "pls" => Some(Self::Pls),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::M3u8 => "m3u8",
            Self::M3u => "m3u",
            Self::Pls => "pls",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaylistImportReport {
    pub playlist: PlaylistSummary,
    pub format: PlaylistFormat,
    pub imported_count: usize,
    pub streams_skipped: usize,
    pub unresolved: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaylistExportReport {
    pub name: String,
    pub file: String,
    pub format: PlaylistFormat,
    pub entries: usize,
    pub relative: bool,
}

/// Decodes text bytes as UTF-8 (stripping BOM) or falls back to ISO-8859-1 (Latin-1),
/// rejecting binary files containing NUL bytes.
fn decode_playlist_text(bytes: &[u8]) -> Result<String> {
    if bytes.contains(&0u8) {
        return Err(Error::InvalidArgument(
            "file appears to be binary, not a text playlist".into(),
        ));
    }
    let body = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    match std::str::from_utf8(body) {
        Ok(s) => Ok(s.to_string()),
        Err(_) => Ok(body.iter().map(|&b| b as char).collect()),
    }
}

fn is_stream_uri(entry: &str) -> bool {
    let lower = entry.to_ascii_lowercase();
    lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("rtsp://")
        || lower.starts_with("mms://")
}

fn parse_raw_entries(text: &str, format: PlaylistFormat) -> (Vec<String>, usize) {
    let mut entries = Vec::new();
    let mut streams_skipped = 0usize;

    match format {
        PlaylistFormat::M3u | PlaylistFormat::M3u8 => {
            for raw_line in text.lines() {
                let line = raw_line.trim();
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                if is_stream_uri(line) {
                    streams_skipped += 1;
                    continue;
                }
                entries.push(line.to_string());
            }
        }
        PlaylistFormat::Pls => {
            let mut numbered: Vec<(usize, String)> = Vec::new();
            for raw_line in text.lines() {
                let line = raw_line.trim();
                if line.is_empty() || line.starts_with('[') || line.starts_with(';') {
                    continue;
                }
                if let Some((key, val)) = line.split_once('=') {
                    let key_trimmed = key.trim();
                    if key_trimmed.len() > 4
                        && key_trimmed[..4].eq_ignore_ascii_case("file")
                    {
                        if let Ok(num) = key_trimmed[4..].parse::<usize>() {
                            let target = val.trim();
                            if !target.is_empty() {
                                if is_stream_uri(target) {
                                    streams_skipped += 1;
                                } else {
                                    numbered.push((num, target.to_string()));
                                }
                            }
                        }
                    }
                }
            }
            numbered.sort_by_key(|(n, _)| *n);
            entries = numbered.into_iter().map(|(_, v)| v).collect();
        }
    }
    (entries, streams_skipped)
}

fn resolve_entry_path(base_dir: &Path, raw: &str) -> PathBuf {
    let cleaned = if let Some(rest) = raw.strip_prefix("file:///") {
        // Keep leading '/' on Unix paths like file:///Users/...; strip it for Windows file:///C:/...
        let is_win_drive = rest.as_bytes().get(1) == Some(&b':')
            && rest.as_bytes().first().is_some_and(|b| b.is_ascii_alphabetic());
        if is_win_drive {
            rest.to_string()
        } else {
            format!("/{rest}")
        }
    } else if let Some(rest) = raw.strip_prefix("file://") {
        rest.to_string()
    } else {
        raw.to_string()
    };
    let p = PathBuf::from(cleaned);
    if p.is_absolute() {
        p
    } else {
        base_dir.join(p)
    }
}

/// Imports an M3U, M3U8, or PLS file into `db` as a saved playlist.
pub fn import_playlist_file(
    db: &LibraryDb,
    file: &Path,
    name_override: Option<&str>,
    replace: bool,
) -> Result<PlaylistImportReport> {
    if !file.is_file() {
        return Err(Error::NotFound(format!(
            "playlist file not found: '{}'",
            file.display()
        )));
    }
    let bytes = std::fs::read(file)?;
    let text = decode_playlist_text(&bytes)?;
    let format = PlaylistFormat::from_path(file).unwrap_or_else(|| {
        if text
            .lines()
            .any(|l| l.trim().eq_ignore_ascii_case("[playlist]"))
        {
            PlaylistFormat::Pls
        } else {
            PlaylistFormat::M3u8
        }
    });

    let playlist_name = name_override
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            file.file_stem()
                .and_then(|s| s.to_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .ok_or_else(|| Error::InvalidArgument("could not determine playlist name".into()))?;

    if !replace && db.find_playlist(&playlist_name)?.is_some() {
        return Err(Error::InvalidArgument(format!(
            "playlist '{playlist_name}' already exists (pass replace=true to overwrite)"
        )));
    }

    let raw_base_dir = file.parent().unwrap_or_else(|| Path::new("."));
    let base_dir = std::fs::canonicalize(raw_base_dir).unwrap_or_else(|_| raw_base_dir.to_path_buf());
    let (raw_entries, streams_skipped) = parse_raw_entries(&text, format);
    let mut resolved_tracks: Vec<TrackRecord> = Vec::new();
    let mut unresolved: Vec<String> = Vec::new();

    for entry in raw_entries {
        let candidate = resolve_entry_path(&base_dir, &entry);
        let normalized = std::fs::canonicalize(&candidate).unwrap_or(candidate);
        let cand_str = normalized.to_string_lossy().to_string();
        if let Some(found) = db.find_track(&cand_str)? {
            resolved_tracks.push(found);
        } else if let Ok(mut list) = resolve_targets(db, &[cand_str]) {
            if let Some(t) = list.pop() {
                resolved_tracks.push(t);
            }
        } else {
            unresolved.push(entry);
        }
    }

    let summary = db.save_queue_as_playlist(&playlist_name, &resolved_tracks)?;
    Ok(PlaylistImportReport {
        playlist: summary,
        format,
        imported_count: resolved_tracks.len(),
        streams_skipped,
        unresolved,
    })
}

fn make_relative_path(base_dir: &Path, target: &Path) -> String {
    let strip_verbatim = |p: &Path| -> PathBuf {
        let s = p.to_string_lossy();
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            PathBuf::from(rest)
        } else {
            p.to_path_buf()
        }
    };
    let b = strip_verbatim(base_dir);
    let t = strip_verbatim(target);
    let b_comps: Vec<Component<'_>> = b.components().collect();
    let t_comps: Vec<Component<'_>> = t.components().collect();

    let mut common = 0usize;
    while common < b_comps.len()
        && common < t_comps.len()
        && b_comps[common]
            .as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case(&t_comps[common].as_os_str().to_string_lossy())
    {
        common += 1;
    }
    if common == 0 {
        return t.to_string_lossy().to_string();
    }
    let mut out = PathBuf::new();
    for _ in common..b_comps.len() {
        out.push("..");
    }
    for comp in &t_comps[common..] {
        out.push(comp.as_os_str());
    }
    out.to_string_lossy().to_string()
}

/// Atomically exports a saved playlist to M3U8, M3U, or PLS.
pub fn export_playlist_file(
    db: &LibraryDb,
    id_or_name: &str,
    dest: &Path,
    format_override: Option<PlaylistFormat>,
    relative: bool,
    force: bool,
) -> Result<PlaylistExportReport> {
    if dest.is_dir() {
        return Err(Error::InvalidArgument(format!(
            "export target '{}' is a directory",
            dest.display()
        )));
    }
    if dest.exists() && !force {
        return Err(Error::InvalidArgument(format!(
            "export target '{}' already exists (pass force=true to overwrite)",
            dest.display()
        )));
    }
    let Some(playlist) = db.find_playlist(id_or_name)? else {
        return Err(Error::NotFound(format!("playlist '{id_or_name}' not found")));
    };
    let format = format_override
        .or_else(|| PlaylistFormat::from_path(dest))
        .unwrap_or(PlaylistFormat::M3u8);
    let tracks = db.list_playlist_tracks(&playlist.id)?;
    let raw_base_dir = dest.parent().unwrap_or_else(|| Path::new("."));
    if !raw_base_dir.as_os_str().is_empty() {
        std::fs::create_dir_all(raw_base_dir)?;
    }
    let base_dir =
        std::fs::canonicalize(raw_base_dir).unwrap_or_else(|_| raw_base_dir.to_path_buf());

    let mut content = String::new();
    match format {
        PlaylistFormat::M3u8 | PlaylistFormat::M3u => {
            content.push_str("#EXTM3U\n");
            for t in &tracks {
                let dur = t.duration_seconds.round() as i64;
                let label = if t.artist.trim().is_empty() {
                    t.title.clone()
                } else {
                    format!("{} - {}", t.artist, t.title)
                };
                content.push_str(&format!("#EXTINF:{dur},{label}\n"));
                let path_str = if relative {
                    make_relative_path(&base_dir, Path::new(&t.path))
                } else {
                    t.path
                        .strip_prefix(r"\\?\")
                        .unwrap_or(&t.path)
                        .to_string()
                };
                content.push_str(&path_str);
                content.push('\n');
            }
        }
        PlaylistFormat::Pls => {
            content.push_str("[playlist]\n");
            for (i, t) in tracks.iter().enumerate() {
                let n = i + 1;
                let path_str = if relative {
                    make_relative_path(&base_dir, Path::new(&t.path))
                } else {
                    t.path
                        .strip_prefix(r"\\?\")
                        .unwrap_or(&t.path)
                        .to_string()
                };
                let label = if t.artist.trim().is_empty() {
                    t.title.clone()
                } else {
                    format!("{} - {}", t.artist, t.title)
                };
                let dur = t.duration_seconds.round() as i64;
                content.push_str(&format!("File{n}={path_str}\n"));
                content.push_str(&format!("Title{n}={label}\n"));
                content.push_str(&format!("Length{n}={dur}\n"));
            }
            content.push_str(&format!("NumberOfEntries={}\nVersion=2\n", tracks.len()));
        }
    }

    let tmp = dest.with_extension(format!("tmp.{}", std::process::id()));
    std::fs::write(&tmp, content.as_bytes())?;
    if dest.exists() {
        let _ = std::fs::remove_file(dest);
    }
    std::fs::rename(&tmp, dest)?;

    Ok(PlaylistExportReport {
        name: playlist.name,
        file: dest.display().to_string(),
        format,
        entries: tracks.len(),
        relative,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_wav(path: &Path) {
        let mut buf = Vec::with_capacity(44 + 44100 * 4);
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&(36u32 + 44100 * 4).to_le_bytes());
        buf.extend_from_slice(b"WAVEfmt ");
        buf.extend_from_slice(&16u32.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.extend_from_slice(&2u16.to_le_bytes());
        buf.extend_from_slice(&44100u32.to_le_bytes());
        buf.extend_from_slice(&(44100u32 * 4).to_le_bytes());
        buf.extend_from_slice(&4u16.to_le_bytes());
        buf.extend_from_slice(&16u16.to_le_bytes());
        buf.extend_from_slice(b"data");
        buf.extend_from_slice(&(44100u32 * 4).to_le_bytes());
        buf.resize(44 + 44100 * 4, 0u8);
        std::fs::write(path, buf).unwrap();
    }

    #[test]
    fn playlist_crud_and_m3u8_pls_import_export_cover_happy_and_unhappy_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let music_dir = tmp.path().join("music").join("Artist").join("Album");
        std::fs::create_dir_all(&music_dir).unwrap();
        let w1 = music_dir.join("01 First.wav");
        let w2 = music_dir.join("02 Second.wav");
        write_wav(&w1);
        write_wav(&w2);

        let db = LibraryDb::open(&tmp.path().join("lib.db")).unwrap();
        db.add_folder(&music_dir).unwrap();
        db.scan_all_folders().unwrap();
        let tracks = db.list_tracks(10).unwrap();
        assert_eq!(tracks.len(), 2);

        // Create, rename (including case-only rename), add, move, remove, clear, delete
        let pl = db.create_playlist("Chill").unwrap();
        let renamed = db.rename_playlist("chill", "CHILL").unwrap();
        assert_eq!(renamed.name, "CHILL");
        let renamed2 = db.rename_playlist(&pl.id, "Evening").unwrap();
        assert_eq!(renamed2.name, "Evening");

        db.add_track_to_playlist(&pl.id, &tracks[0]).unwrap();
        db.add_track_to_playlist(&pl.id, &tracks[1]).unwrap();
        db.move_playlist_entry("Evening", 1, 0).unwrap();
        let moved_tracks = db.list_playlist_tracks(&pl.id).unwrap();
        assert_eq!(moved_tracks[0].id, tracks[1].id);

        // Export M3U8 (relative) & PLS (absolute)
        let m3u8_path = tmp.path().join("evening.m3u8");
        let exp = export_playlist_file(&db, "Evening", &m3u8_path, None, true, false).unwrap();
        assert_eq!(exp.entries, 2);
        assert_eq!(exp.format, PlaylistFormat::M3u8);
        assert!(exp.relative);
        let m3u8_text = std::fs::read_to_string(&m3u8_path).unwrap();
        assert!(
            !m3u8_text.contains(".."),
            "relative export should not emit parent traversal across symlinks: {m3u8_text}"
        );
        // Roundtrip relative M3U8 import resolves both tracks cleanly
        let imp_rel = import_playlist_file(&db, &m3u8_path, Some("FromRelM3u8"), false).unwrap();
        assert_eq!(imp_rel.imported_count, 2);
        assert!(imp_rel.unresolved.is_empty());
        // Existing export without force errors
        assert!(export_playlist_file(&db, "Evening", &m3u8_path, None, true, false).is_err());

        // file:/// URI normalization preserves leading slash on Unix and drive letter on Windows
        assert_eq!(
            resolve_entry_path(Path::new("/base"), "file:///Users/test/song.flac"),
            PathBuf::from("/Users/test/song.flac")
        );
        #[cfg(windows)]
        assert_eq!(
            resolve_entry_path(Path::new("C:\\base"), "file:///C:/Music/song.flac"),
            PathBuf::from("C:/Music/song.flac")
        );

        let pls_path = tmp.path().join("evening.pls");
        let exp_pls = export_playlist_file(&db, "Evening", &pls_path, None, false, false).unwrap();
        assert_eq!(exp_pls.format, PlaylistFormat::Pls);
        let pls_text = std::fs::read_to_string(&pls_path).unwrap();
        assert!(pls_text.contains("[playlist]"));
        assert!(pls_text.contains("NumberOfEntries=2"));

        // Import M3U8 with stream + missing line -> imports valid tracks, skips stream, reports missing
        let mixed_m3u = tmp.path().join("mixed.m3u8");
        std::fs::write(
            &mixed_m3u,
            format!(
                "#EXTM3U\nhttp://stream.example.com/live\n{}\nmissing_song.flac\n",
                w1.display()
            ),
        )
        .unwrap();
        let imp = import_playlist_file(&db, &mixed_m3u, Some("Imported"), false).unwrap();
        assert_eq!(imp.imported_count, 1);
        assert_eq!(imp.streams_skipped, 1);
        assert_eq!(imp.unresolved, vec!["missing_song.flac"]);
        // Duplicate without replace fails; with replace succeeds
        assert!(import_playlist_file(&db, &mixed_m3u, Some("imported"), false).is_err());
        assert!(import_playlist_file(&db, &mixed_m3u, Some("imported"), true).is_ok());

        // Import PLS
        let imp_pls = import_playlist_file(&db, &pls_path, Some("FromPls"), false).unwrap();
        assert_eq!(imp_pls.format, PlaylistFormat::Pls);
        assert_eq!(imp_pls.imported_count, 2);

        // Reject binary file as playlist
        let bin_file = tmp.path().join("bad.m3u");
        std::fs::write(&bin_file, b"PNG\0\x01\x02").unwrap();
        assert!(import_playlist_file(&db, &bin_file, None, false).is_err());

        // Remove entry, clear, delete
        assert!(db.remove_playlist_entry("Evening", 0).unwrap());
        assert_eq!(db.list_playlist_tracks(&pl.id).unwrap().len(), 1);
        assert_eq!(db.clear_playlist("Evening").unwrap(), 1);
        assert!(db.delete_playlist("Evening").unwrap());
        assert!(db.find_playlist("Evening").unwrap().is_none());
    }
}
