use std::collections::HashSet;
use std::path::Path;

use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use walkdir::WalkDir;

use crate::radio::RadioFilter;
use crate::tags;
use crate::{Error, Result};

pub const SCHEMA_VERSION: i32 = 1;

const AUDIO_EXTENSIONS: &[&str] = &[
    "flac", "mp3", "m4a", "aac", "ogg", "opus", "wav", "aiff", "aif", "wv", "alac", "dsf", "dff",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FolderRecord {
    pub id: String,
    pub path: String,
    pub added_utc: i64,
    pub last_scan_utc: Option<i64>,
    pub track_count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackRecord {
    pub id: String,
    pub path: String,
    pub path_key: String,
    pub folder_id: String,
    pub title: String,
    pub artist: String,
    pub album_artist: String,
    pub album: String,
    pub album_id: String,
    pub track_number: Option<i32>,
    pub disc_number: Option<i32>,
    pub year: Option<i32>,
    pub genre: Option<String>,
    pub duration_seconds: f64,
    pub format: String,
    pub sample_rate: i32,
    pub bits_per_sample: Option<i32>,
    pub bitrate_kbps: Option<i32>,
    pub channels: i32,
    pub is_lossless: bool,
    pub is_hi_res: bool,
    pub has_embedded_cover: bool,
    pub replaygain_track_gain: Option<f64>,
    pub replaygain_track_peak: Option<f64>,
    pub replaygain_album_gain: Option<f64>,
    pub replaygain_album_peak: Option<f64>,
    pub size_bytes: i64,
    pub modified_utc: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlbumSummary {
    pub album_id: String,
    pub title: String,
    pub album_artist: String,
    pub year: Option<i32>,
    pub genre: Option<String>,
    pub track_count: i64,
    pub duration_seconds: f64,
    pub is_hi_res: bool,
    pub representative_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaylistSummary {
    pub id: String,
    pub name: String,
    pub track_count: i64,
    pub duration_seconds: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScanIssueRecord {
    pub id: String,
    pub path: String,
    pub kind: String,
    pub message: String,
    pub at_utc: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LibraryStats {
    pub folders: i64,
    pub tracks: i64,
    pub albums: i64,
    pub playlists: i64,
    pub favorites: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScanReport {
    pub folders_scanned: usize,
    pub tracks_added: usize,
    pub tracks_updated: usize,
    pub tracks_removed: usize,
    pub issues_recorded: usize,
}

#[derive(Debug, Clone)]
pub struct ScanProgress {
    pub folder_index: usize,
    pub folder_count: usize,
    pub files_scanned: usize,
    pub tracks_added: usize,
    pub tracks_updated: usize,
    pub current_file: String,
}

pub struct LibraryDb {
    conn: Connection,
}

const TRACK_COLUMNS: &str = "id, path, path_key, folder_id, title, artist, album_artist, album, album_id,
    track_number, disc_number, year, genre, duration_seconds, format, sample_rate,
    bits_per_sample, bitrate_kbps, channels, is_lossless, is_hi_res, has_embedded_cover,
    replaygain_track_gain, replaygain_track_peak, replaygain_album_gain, replaygain_album_peak,
    size_bytes, modified_utc";

impl LibraryDb {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        let db = Self { conn };
        db.init()?;
        Ok(db)
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        let db = Self { conn };
        db.init()?;
        Ok(db)
    }

    fn init(&self) -> Result<()> {
        self.conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;",
        )?;

        let version: i32 = self
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))?;

        if version == 0 {
            self.conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS folders (
                    id TEXT PRIMARY KEY,
                    path TEXT NOT NULL UNIQUE,
                    added_utc INTEGER NOT NULL,
                    last_scan_utc INTEGER,
                    track_count INTEGER NOT NULL DEFAULT 0
                );

                CREATE TABLE IF NOT EXISTS tracks (
                    id TEXT PRIMARY KEY,
                    path TEXT NOT NULL,
                    path_key TEXT NOT NULL UNIQUE,
                    folder_id TEXT NOT NULL REFERENCES folders(id) ON DELETE CASCADE,
                    title TEXT NOT NULL,
                    artist TEXT NOT NULL DEFAULT '',
                    album_artist TEXT NOT NULL DEFAULT '',
                    album TEXT NOT NULL DEFAULT '',
                    album_id TEXT NOT NULL,
                    track_number INTEGER,
                    disc_number INTEGER,
                    year INTEGER,
                    genre TEXT,
                    duration_seconds REAL NOT NULL DEFAULT 0,
                    format TEXT NOT NULL DEFAULT '',
                    sample_rate INTEGER NOT NULL DEFAULT 44100,
                    bits_per_sample INTEGER,
                    bitrate_kbps INTEGER,
                    channels INTEGER NOT NULL DEFAULT 2,
                    is_lossless INTEGER NOT NULL DEFAULT 0,
                    is_hi_res INTEGER NOT NULL DEFAULT 0,
                    has_embedded_cover INTEGER NOT NULL DEFAULT 0,
                    replaygain_track_gain REAL,
                    replaygain_track_peak REAL,
                    replaygain_album_gain REAL,
                    replaygain_album_peak REAL,
                    size_bytes INTEGER NOT NULL DEFAULT 0,
                    modified_utc INTEGER NOT NULL DEFAULT 0
                );

                CREATE INDEX IF NOT EXISTS idx_tracks_folder ON tracks(folder_id);
                CREATE INDEX IF NOT EXISTS idx_tracks_album ON tracks(album_id);
                CREATE INDEX IF NOT EXISTS idx_tracks_artist ON tracks(artist COLLATE NOCASE);
                CREATE INDEX IF NOT EXISTS idx_tracks_genre ON tracks(genre COLLATE NOCASE);
                CREATE INDEX IF NOT EXISTS idx_tracks_year ON tracks(year);
                CREATE INDEX IF NOT EXISTS idx_tracks_format ON tracks(format COLLATE NOCASE);

                CREATE TABLE IF NOT EXISTS playlists (
                    id TEXT PRIMARY KEY,
                    name TEXT NOT NULL,
                    name_key TEXT NOT NULL UNIQUE,
                    created_utc INTEGER NOT NULL,
                    modified_utc INTEGER NOT NULL
                );

                CREATE TABLE IF NOT EXISTS playlist_entries (
                    playlist_id TEXT NOT NULL REFERENCES playlists(id) ON DELETE CASCADE,
                    position INTEGER NOT NULL,
                    track_id TEXT,
                    path TEXT NOT NULL,
                    title TEXT,
                    artist TEXT,
                    duration_seconds REAL,
                    PRIMARY KEY (playlist_id, position)
                );

                CREATE TABLE IF NOT EXISTS favorites (
                    track_id TEXT PRIMARY KEY,
                    path_key TEXT NOT NULL,
                    added_utc INTEGER NOT NULL
                );
                CREATE INDEX IF NOT EXISTS idx_favorites_path ON favorites(path_key);

                CREATE TABLE IF NOT EXISTS scan_issues (
                    id TEXT PRIMARY KEY,
                    path TEXT NOT NULL,
                    kind TEXT NOT NULL,
                    message TEXT NOT NULL,
                    at_utc INTEGER NOT NULL
                );",
            )?;
            self.conn
                .execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION};"))?;
        }
        Ok(())
    }

    pub fn add_folder(&self, path: &Path) -> Result<FolderRecord> {
        let canonical = normalize_path(path);
        if let Some(existing) = self.find_folder_by_path(&canonical)? {
            return Ok(existing);
        }
        let id = Uuid::now_v7().to_string();
        let now = Utc::now().timestamp();
        self.conn.execute(
            "INSERT INTO folders (id, path, added_utc, last_scan_utc, track_count) VALUES (?1, ?2, ?3, NULL, 0)",
            params![id, canonical, now],
        )?;
        Ok(FolderRecord {
            id,
            path: canonical,
            added_utc: now,
            last_scan_utc: None,
            track_count: 0,
        })
    }

    pub fn remove_folder(&self, path_or_id: &str) -> Result<bool> {
        let normalized = normalize_path(Path::new(path_or_id));
        let changed = self.conn.execute(
            "DELETE FROM folders WHERE id = ?1 OR path = ?2",
            params![path_or_id, normalized],
        )?;
        Ok(changed > 0)
    }

    pub fn list_folders(&self) -> Result<Vec<FolderRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, path, added_utc, last_scan_utc, track_count FROM folders ORDER BY path COLLATE NOCASE",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(FolderRecord {
                id: r.get(0)?,
                path: r.get(1)?,
                added_utc: r.get(2)?,
                last_scan_utc: r.get(3)?,
                track_count: r.get(4)?,
            })
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    fn find_folder_by_path(&self, path: &str) -> Result<Option<FolderRecord>> {
        self.conn
            .query_row(
                "SELECT id, path, added_utc, last_scan_utc, track_count FROM folders WHERE path = ?1",
                params![path],
                |r| {
                    Ok(FolderRecord {
                        id: r.get(0)?,
                        path: r.get(1)?,
                        added_utc: r.get(2)?,
                        last_scan_utc: r.get(3)?,
                        track_count: r.get(4)?,
                    })
                },
            )
            .optional()
            .map_err(Error::from)
    }

    pub fn upsert_track(&self, track: &TrackRecord) -> Result<()> {
        self.conn.execute(
            "INSERT INTO tracks (
                id, path, path_key, folder_id, title, artist, album_artist, album, album_id,
                track_number, disc_number, year, genre, duration_seconds, format, sample_rate,
                bits_per_sample, bitrate_kbps, channels, is_lossless, is_hi_res, has_embedded_cover,
                replaygain_track_gain, replaygain_track_peak, replaygain_album_gain, replaygain_album_peak,
                size_bytes, modified_utc
            ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9,
                ?10, ?11, ?12, ?13, ?14, ?15, ?16,
                ?17, ?18, ?19, ?20, ?21, ?22,
                ?23, ?24, ?25, ?26,
                ?27, ?28
            )
            ON CONFLICT(path_key) DO UPDATE SET
                path = excluded.path,
                folder_id = excluded.folder_id,
                title = excluded.title,
                artist = excluded.artist,
                album_artist = excluded.album_artist,
                album = excluded.album,
                album_id = excluded.album_id,
                track_number = excluded.track_number,
                disc_number = excluded.disc_number,
                year = excluded.year,
                genre = excluded.genre,
                duration_seconds = excluded.duration_seconds,
                format = excluded.format,
                sample_rate = excluded.sample_rate,
                bits_per_sample = excluded.bits_per_sample,
                bitrate_kbps = excluded.bitrate_kbps,
                channels = excluded.channels,
                is_lossless = excluded.is_lossless,
                is_hi_res = excluded.is_hi_res,
                has_embedded_cover = excluded.has_embedded_cover,
                replaygain_track_gain = excluded.replaygain_track_gain,
                replaygain_track_peak = excluded.replaygain_track_peak,
                replaygain_album_gain = excluded.replaygain_album_gain,
                replaygain_album_peak = excluded.replaygain_album_peak,
                size_bytes = excluded.size_bytes,
                modified_utc = excluded.modified_utc",
            params![
                track.id,
                track.path,
                track.path_key,
                track.folder_id,
                track.title,
                track.artist,
                track.album_artist,
                track.album,
                track.album_id,
                track.track_number,
                track.disc_number,
                track.year,
                track.genre,
                track.duration_seconds,
                track.format,
                track.sample_rate,
                track.bits_per_sample,
                track.bitrate_kbps,
                track.channels,
                i32::from(track.is_lossless),
                i32::from(track.is_hi_res),
                i32::from(track.has_embedded_cover),
                track.replaygain_track_gain,
                track.replaygain_track_peak,
                track.replaygain_album_gain,
                track.replaygain_album_peak,
                track.size_bytes,
                track.modified_utc,
            ],
        )?;
        Ok(())
    }

    pub fn scan_all_folders(&self) -> Result<ScanReport> {
        self.scan_all_folders_with_progress(|_| {})
    }

    pub fn scan_all_folders_with_progress<F>(&self, mut on_progress: F) -> Result<ScanReport>
    where
        F: FnMut(ScanProgress),
    {
        let folders = self.list_folders()?;
        let folder_count = folders.len();
        self.conn.execute("DELETE FROM scan_issues", [])?;

        let mut report = ScanReport {
            folders_scanned: 0,
            tracks_added: 0,
            tracks_updated: 0,
            tracks_removed: 0,
            issues_recorded: 0,
        };
        let mut files_scanned = 0usize;

        for (folder_idx, folder) in folders.into_iter().enumerate() {
            let root = Path::new(&folder.path);
            if !root.exists() {
                self.record_scan_issue(&folder.path, "folder_missing", "folder does not exist")?;
                report.issues_recorded += 1;
                continue;
            }
            report.folders_scanned += 1;

            let mut seen_keys = HashSet::new();
            for entry in WalkDir::new(root).into_iter().filter_map(|e| e.ok()) {
                if !entry.file_type().is_file() {
                    continue;
                }
                let ext = entry
                    .path()
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|s| s.to_ascii_lowercase())
                    .unwrap_or_default();
                if !AUDIO_EXTENSIONS.contains(&ext.as_str()) {
                    continue;
                }
                files_scanned += 1;
                let file_name = entry
                    .path()
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or_default()
                    .to_string();
                let path_str = normalize_path(entry.path());
                let key = path_key(&path_str);
                seen_keys.insert(key.clone());

                let Ok(meta) = entry.metadata() else {
                    self.record_scan_issue(&path_str, "unreadable", "could not read file metadata")?;
                    report.issues_recorded += 1;
                    on_progress(ScanProgress {
                        folder_index: folder_idx + 1,
                        folder_count,
                        files_scanned,
                        tracks_added: report.tracks_added,
                        tracks_updated: report.tracks_updated,
                        current_file: file_name,
                    });
                    continue;
                };
                let size_bytes = meta.len() as i64;
                let modified_utc = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0);

                let existing: Option<(String, i64, i64)> = self
                    .conn
                    .query_row(
                        "SELECT id, size_bytes, modified_utc FROM tracks WHERE path_key = ?1",
                        params![key],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .optional()?;

                let is_update = if let Some((_, old_size, old_mtime)) = &existing {
                    if *old_size == size_bytes && *old_mtime == modified_utc {
                        on_progress(ScanProgress {
                            folder_index: folder_idx + 1,
                            folder_count,
                            files_scanned,
                            tracks_added: report.tracks_added,
                            tracks_updated: report.tracks_updated,
                            current_file: file_name,
                        });
                        continue;
                    }
                    true
                } else {
                    false
                };

                let track_id = existing
                    .map(|(id, _, _)| id)
                    .unwrap_or_else(|| Uuid::now_v7().to_string());

                let record = match tags::read_track_metadata(entry.path()) {
                    Ok(m) => TrackRecord {
                        id: track_id,
                        path: path_str,
                        path_key: key,
                        folder_id: folder.id.clone(),
                        title: m.title,
                        artist: m.artist,
                        album_id: album_key(&m.album_artist, &m.album),
                        album_artist: m.album_artist,
                        album: m.album,
                        track_number: m.track_number,
                        disc_number: m.disc_number,
                        year: m.year,
                        genre: m.genre,
                        duration_seconds: m.duration_seconds,
                        format: m.format,
                        sample_rate: m.sample_rate,
                        bits_per_sample: m.bits_per_sample,
                        bitrate_kbps: m.bitrate_kbps,
                        channels: m.channels,
                        is_lossless: m.is_lossless,
                        is_hi_res: m.is_hi_res,
                        has_embedded_cover: m.has_embedded_cover,
                        replaygain_track_gain: m.replaygain_track_gain,
                        replaygain_track_peak: m.replaygain_track_peak,
                        replaygain_album_gain: m.replaygain_album_gain,
                        replaygain_album_peak: m.replaygain_album_peak,
                        size_bytes,
                        modified_utc,
                    },
                    Err(reason) => {
                        self.record_scan_issue(&path_str, "unreadable", &reason)?;
                        report.issues_recorded += 1;
                        on_progress(ScanProgress {
                            folder_index: folder_idx + 1,
                            folder_count,
                            files_scanned,
                            tracks_added: report.tracks_added,
                            tracks_updated: report.tracks_updated,
                            current_file: file_name,
                        });
                        continue;
                    }
                };
                self.upsert_track(&record)?;
                if is_update {
                    report.tracks_updated += 1;
                } else {
                    report.tracks_added += 1;
                }
                on_progress(ScanProgress {
                    folder_index: folder_idx + 1,
                    folder_count,
                    files_scanned,
                    tracks_added: report.tracks_added,
                    tracks_updated: report.tracks_updated,
                    current_file: file_name,
                });
            }

            let mut stmt = self
                .conn
                .prepare("SELECT path_key FROM tracks WHERE folder_id = ?1")?;
            let existing_keys: Vec<String> = stmt
                .query_map(params![folder.id], |r| r.get(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            for key in existing_keys {
                if !seen_keys.contains(&key) {
                    self.conn
                        .execute("DELETE FROM tracks WHERE path_key = ?1", params![key])?;
                    report.tracks_removed += 1;
                }
            }

            let count: i64 = self.conn.query_row(
                "SELECT COUNT(*) FROM tracks WHERE folder_id = ?1",
                params![folder.id],
                |r| r.get(0),
            )?;
            self.conn.execute(
                "UPDATE folders SET last_scan_utc = ?1, track_count = ?2 WHERE id = ?3",
                params![Utc::now().timestamp(), count, folder.id],
            )?;
        }

        Ok(report)
    }

    fn record_scan_issue(&self, path: &str, kind: &str, message: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO scan_issues (id, path, kind, message, at_utc) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                Uuid::now_v7().to_string(),
                path,
                kind,
                message,
                Utc::now().timestamp()
            ],
        )?;
        Ok(())
    }

    pub fn list_scan_issues(&self) -> Result<Vec<ScanIssueRecord>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, path, kind, message, at_utc FROM scan_issues ORDER BY at_utc DESC")?;
        let rows = stmt.query_map([], |r| {
            Ok(ScanIssueRecord {
                id: r.get(0)?,
                path: r.get(1)?,
                kind: r.get(2)?,
                message: r.get(3)?,
                at_utc: r.get(4)?,
            })
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    pub fn find_track(&self, id_or_path: &str) -> Result<Option<TrackRecord>> {
        let normalized = path_key(&normalize_path(Path::new(id_or_path)));
        let sql = format!("SELECT {TRACK_COLUMNS} FROM tracks WHERE id = ?1 OR path_key = ?2 LIMIT 1");
        self.conn
            .query_row(&sql, params![id_or_path, normalized], map_track)
            .optional()
            .map_err(Error::from)
    }

    pub fn list_tracks(&self, limit: usize) -> Result<Vec<TrackRecord>> {
        let sql = format!(
            "SELECT {TRACK_COLUMNS} FROM tracks
             ORDER BY album_artist COLLATE NOCASE, album COLLATE NOCASE, disc_number, track_number, title COLLATE NOCASE
             LIMIT ?1"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params![limit as i64], map_track)?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    pub fn list_unmeasured_tracks(&self, limit: usize) -> Result<Vec<TrackRecord>> {
        let sql = format!(
            "SELECT {TRACK_COLUMNS} FROM tracks
             WHERE replaygain_track_gain IS NULL
             ORDER BY modified_utc DESC
             LIMIT ?1"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params![limit as i64], map_track)?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    pub fn update_track_replaygain(
        &self,
        track_id: &str,
        track_gain_db: f64,
        track_peak: f64,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE tracks SET replaygain_track_gain = ?1, replaygain_track_peak = ?2 WHERE id = ?3",
            params![track_gain_db, track_peak, track_id],
        )?;
        Ok(())
    }

    pub fn list_album_tracks(&self, album_id: &str) -> Result<Vec<TrackRecord>> {
        let sql = format!(
            "SELECT {TRACK_COLUMNS} FROM tracks
             WHERE album_id = ?1
             ORDER BY disc_number, track_number, title COLLATE NOCASE"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params![album_id], map_track)?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    pub fn list_albums(&self) -> Result<Vec<AlbumSummary>> {
        let mut stmt = self.conn.prepare(
            "SELECT album_id, album, album_artist, MAX(year), MAX(genre),
                    COUNT(*), COALESCE(SUM(duration_seconds), 0), MAX(is_hi_res), MIN(path)
             FROM tracks
             GROUP BY album_id
             ORDER BY album_artist COLLATE NOCASE, album COLLATE NOCASE",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(AlbumSummary {
                album_id: r.get(0)?,
                title: r.get(1)?,
                album_artist: r.get(2)?,
                year: r.get(3)?,
                genre: r.get(4)?,
                track_count: r.get(5)?,
                duration_seconds: r.get(6)?,
                is_hi_res: r.get::<_, i32>(7)? != 0,
                representative_path: r.get(8)?,
            })
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    pub fn create_playlist(&self, name: &str) -> Result<PlaylistSummary> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(Error::InvalidArgument("playlist name must not be empty".into()));
        }
        let id = Uuid::now_v7().to_string();
        let now = Utc::now().timestamp();
        self.conn.execute(
            "INSERT INTO playlists (id, name, name_key, created_utc, modified_utc) VALUES (?1, ?2, ?3, ?4, ?4)",
            params![id, trimmed, trimmed.to_lowercase(), now],
        )?;
        Ok(PlaylistSummary {
            id,
            name: trimmed.to_string(),
            track_count: 0,
            duration_seconds: 0.0,
        })
    }

    /// Creates a new playlist (or replaces entries of an existing playlist with the same name)
    /// from the given track list.
    pub fn save_queue_as_playlist(
        &self,
        name: &str,
        tracks: &[TrackRecord],
    ) -> Result<PlaylistSummary> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(Error::InvalidArgument("playlist name must not be empty".into()));
        }
        let now = Utc::now().timestamp();
        let key = trimmed.to_lowercase();
        let existing_id: Option<String> = self
            .conn
            .query_row(
                "SELECT id FROM playlists WHERE name_key = ?1",
                params![key],
                |r| r.get(0),
            )
            .optional()?;

        let playlist_id = if let Some(id) = existing_id {
            self.conn.execute(
                "DELETE FROM playlist_entries WHERE playlist_id = ?1",
                params![id],
            )?;
            self.conn.execute(
                "UPDATE playlists SET name = ?1, modified_utc = ?2 WHERE id = ?3",
                params![trimmed, now, id],
            )?;
            id
        } else {
            let id = Uuid::now_v7().to_string();
            self.conn.execute(
                "INSERT INTO playlists (id, name, name_key, created_utc, modified_utc) VALUES (?1, ?2, ?3, ?4, ?4)",
                params![id, trimmed, key, now],
            )?;
            id
        };

        for (pos, track) in tracks.iter().enumerate() {
            self.conn.execute(
                "INSERT INTO playlist_entries (playlist_id, position, track_id, path, title, artist, duration_seconds)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    playlist_id,
                    pos as i64,
                    track.id,
                    track.path,
                    track.title,
                    track.artist,
                    track.duration_seconds
                ],
            )?;
        }

        let duration_seconds: f64 = tracks.iter().map(|t| t.duration_seconds).sum();
        Ok(PlaylistSummary {
            id: playlist_id,
            name: trimmed.to_string(),
            track_count: tracks.len() as i64,
            duration_seconds,
        })
    }

    pub fn add_track_to_playlist(&self, playlist_id: &str, track: &TrackRecord) -> Result<()> {
        let next_pos: i64 = self.conn.query_row(
            "SELECT COALESCE(MAX(position) + 1, 0) FROM playlist_entries WHERE playlist_id = ?1",
            params![playlist_id],
            |r| r.get(0),
        )?;
        self.conn.execute(
            "INSERT INTO playlist_entries (playlist_id, position, track_id, path, title, artist, duration_seconds)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                playlist_id,
                next_pos,
                track.id,
                track.path,
                track.title,
                track.artist,
                track.duration_seconds
            ],
        )?;
        self.conn.execute(
            "UPDATE playlists SET modified_utc = ?1 WHERE id = ?2",
            params![Utc::now().timestamp(), playlist_id],
        )?;
        Ok(())
    }

    pub fn list_playlists(&self) -> Result<Vec<PlaylistSummary>> {
        let mut stmt = self.conn.prepare(
            "SELECT p.id, p.name, COUNT(e.position),
                    COALESCE(SUM(COALESCE(t.duration_seconds, e.duration_seconds, 0)), 0)
             FROM playlists p
             LEFT JOIN playlist_entries e ON e.playlist_id = p.id
             LEFT JOIN tracks t ON t.id = e.track_id
             GROUP BY p.id
             ORDER BY p.name COLLATE NOCASE",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(PlaylistSummary {
                id: r.get(0)?,
                name: r.get(1)?,
                track_count: r.get(2)?,
                duration_seconds: r.get(3)?,
            })
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    pub fn find_playlist(&self, id_or_name: &str) -> Result<Option<PlaylistSummary>> {
        let trimmed = id_or_name.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        let all = self.list_playlists()?;
        Ok(all
            .into_iter()
            .find(|p| p.id.eq_ignore_ascii_case(trimmed) || p.name.eq_ignore_ascii_case(trimmed)))
    }

    pub fn rename_playlist(&self, id_or_name: &str, new_name: &str) -> Result<PlaylistSummary> {
        let new_trimmed = new_name.trim();
        if new_trimmed.is_empty() {
            return Err(Error::InvalidArgument(
                "new playlist name must not be empty".into(),
            ));
        }
        let Some(existing) = self.find_playlist(id_or_name)? else {
            return Err(Error::NotFound(format!("playlist '{id_or_name}' not found")));
        };
        let new_key = new_trimmed.to_lowercase();
        let conflict: Option<String> = self
            .conn
            .query_row(
                "SELECT id FROM playlists WHERE name_key = ?1 AND id != ?2",
                params![new_key, existing.id],
                |r| r.get(0),
            )
            .optional()?;
        if conflict.is_some() {
            return Err(Error::InvalidArgument(format!(
                "playlist '{new_trimmed}' already exists"
            )));
        }
        let now = Utc::now().timestamp();
        self.conn.execute(
            "UPDATE playlists SET name = ?1, name_key = ?2, modified_utc = ?3 WHERE id = ?4",
            params![new_trimmed, new_key, now, existing.id],
        )?;
        Ok(PlaylistSummary {
            name: new_trimmed.to_string(),
            ..existing
        })
    }

    pub fn delete_playlist(&self, id_or_name: &str) -> Result<bool> {
        let Some(existing) = self.find_playlist(id_or_name)? else {
            return Ok(false);
        };
        self.conn.execute(
            "DELETE FROM playlist_entries WHERE playlist_id = ?1",
            params![existing.id],
        )?;
        let rows = self
            .conn
            .execute("DELETE FROM playlists WHERE id = ?1", params![existing.id])?;
        Ok(rows > 0)
    }

    pub fn clear_playlist(&self, id_or_name: &str) -> Result<usize> {
        let Some(existing) = self.find_playlist(id_or_name)? else {
            return Err(Error::NotFound(format!("playlist '{id_or_name}' not found")));
        };
        let removed = self.conn.execute(
            "DELETE FROM playlist_entries WHERE playlist_id = ?1",
            params![existing.id],
        )?;
        self.conn.execute(
            "UPDATE playlists SET modified_utc = ?1 WHERE id = ?2",
            params![Utc::now().timestamp(), existing.id],
        )?;
        Ok(removed)
    }

    pub fn remove_playlist_entry(&self, id_or_name: &str, zero_based_index: usize) -> Result<bool> {
        let Some(existing) = self.find_playlist(id_or_name)? else {
            return Err(Error::NotFound(format!("playlist '{id_or_name}' not found")));
        };
        let mut stmt = self.conn.prepare(
            "SELECT position, track_id, path, title, artist, duration_seconds
             FROM playlist_entries WHERE playlist_id = ?1 ORDER BY position ASC",
        )?;
        let mut entries: Vec<(String, String, String, String, f64)> = stmt
            .query_map(params![existing.id], |r| {
                Ok((r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        drop(stmt);

        if zero_based_index >= entries.len() {
            return Err(Error::InvalidArgument(format!(
                "playlist index {zero_based_index} out of range (len {})",
                entries.len()
            )));
        }
        entries.remove(zero_based_index);
        self.rewrite_playlist_entries(&existing.id, &entries)?;
        Ok(true)
    }

    pub fn move_playlist_entry(
        &self,
        id_or_name: &str,
        from: usize,
        to: usize,
    ) -> Result<()> {
        let Some(existing) = self.find_playlist(id_or_name)? else {
            return Err(Error::NotFound(format!("playlist '{id_or_name}' not found")));
        };
        let mut stmt = self.conn.prepare(
            "SELECT track_id, path, title, artist, duration_seconds
             FROM playlist_entries WHERE playlist_id = ?1 ORDER BY position ASC",
        )?;
        let mut entries: Vec<(String, String, String, String, f64)> = stmt
            .query_map(params![existing.id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        drop(stmt);

        if from >= entries.len() || to >= entries.len() {
            return Err(Error::InvalidArgument(format!(
                "playlist move ({from} -> {to}) out of range (len {})",
                entries.len()
            )));
        }
        if from == to {
            return Ok(());
        }
        let item = entries.remove(from);
        entries.insert(to, item);
        self.rewrite_playlist_entries(&existing.id, &entries)
    }

    fn rewrite_playlist_entries(
        &self,
        playlist_id: &str,
        entries: &[(String, String, String, String, f64)],
    ) -> Result<()> {
        self.conn.execute(
            "DELETE FROM playlist_entries WHERE playlist_id = ?1",
            params![playlist_id],
        )?;
        for (pos, (track_id, path, title, artist, dur)) in entries.iter().enumerate() {
            self.conn.execute(
                "INSERT INTO playlist_entries (playlist_id, position, track_id, path, title, artist, duration_seconds)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![playlist_id, pos as i64, track_id, path, title, artist, dur],
            )?;
        }
        self.conn.execute(
            "UPDATE playlists SET modified_utc = ?1 WHERE id = ?2",
            params![Utc::now().timestamp(), playlist_id],
        )?;
        Ok(())
    }

    pub fn list_playlist_tracks(&self, playlist_id: &str) -> Result<Vec<TrackRecord>> {
        Ok(self
            .list_playlist_track_entries(playlist_id)?
            .into_iter()
            .map(|(_, track)| track)
            .collect())
    }

    pub fn list_playlist_track_entries(
        &self,
        playlist_id: &str,
    ) -> Result<Vec<(usize, TrackRecord)>> {
        let qualified: String = TRACK_COLUMNS
            .split(',')
            .map(|c| format!("t.{}", c.trim()))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT {qualified}, e.position
             FROM playlist_entries e
             JOIN tracks t ON t.id = e.track_id OR t.path = e.path
             WHERE e.playlist_id = ?1
             ORDER BY e.position ASC"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params![playlist_id], |r| {
            let track = map_track(r)?;
            let pos: i64 = r.get(28)?;
            Ok((pos.max(0) as usize, track))
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    pub fn toggle_favorite(&self, track_id: &str) -> Result<bool> {
        let exists: Option<String> = self
            .conn
            .query_row(
                "SELECT track_id FROM favorites WHERE track_id = ?1",
                params![track_id],
                |r| r.get(0),
            )
            .optional()?;
        if exists.is_some() {
            self.conn
                .execute("DELETE FROM favorites WHERE track_id = ?1", params![track_id])?;
            return Ok(false);
        }
        let path_key: String = self
            .conn
            .query_row(
                "SELECT path_key FROM tracks WHERE id = ?1",
                params![track_id],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| Error::NotFound(format!("track '{track_id}'")))?;
        self.conn.execute(
            "INSERT INTO favorites (track_id, path_key, added_utc) VALUES (?1, ?2, ?3)",
            params![track_id, path_key, Utc::now().timestamp()],
        )?;
        Ok(true)
    }

    pub fn list_favorite_ids(&self) -> Result<HashSet<String>> {
        let mut stmt = self.conn.prepare("SELECT track_id FROM favorites")?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<std::result::Result<HashSet<_>, _>>()?)
    }

    pub fn list_favorite_tracks(&self) -> Result<Vec<TrackRecord>> {
        let qualified: String = TRACK_COLUMNS
            .split(',')
            .map(|c| format!("t.{}", c.trim()))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT {qualified}
             FROM favorites f
             JOIN tracks t ON t.id = f.track_id
             ORDER BY f.added_utc DESC, t.title COLLATE NOCASE"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map([], map_track)?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    pub fn radio_pool(&self, filter: &RadioFilter) -> Result<Vec<TrackRecord>> {
        let all = self.list_tracks(usize::MAX)?;
        let favs = if filter.favorites {
            self.list_favorite_ids()?
        } else {
            HashSet::new()
        };
        Ok(all
            .into_iter()
            .filter(|t| matches_radio_filter(t, filter, &favs))
            .collect())
    }

    pub fn stats(&self) -> Result<LibraryStats> {
        let folders: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM folders", [], |r| r.get(0))?;
        let tracks: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM tracks", [], |r| r.get(0))?;
        let albums: i64 = self
            .conn
            .query_row("SELECT COUNT(DISTINCT album_id) FROM tracks", [], |r| r.get(0))?;
        let playlists: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM playlists", [], |r| r.get(0))?;
        let favorites: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM favorites", [], |r| r.get(0))?;
        Ok(LibraryStats {
            folders,
            tracks,
            albums,
            playlists,
            favorites,
        })
    }
}

fn map_track(r: &rusqlite::Row<'_>) -> rusqlite::Result<TrackRecord> {
    Ok(TrackRecord {
        id: r.get(0)?,
        path: r.get(1)?,
        path_key: r.get(2)?,
        folder_id: r.get(3)?,
        title: r.get(4)?,
        artist: r.get(5)?,
        album_artist: r.get(6)?,
        album: r.get(7)?,
        album_id: r.get(8)?,
        track_number: r.get(9)?,
        disc_number: r.get(10)?,
        year: r.get(11)?,
        genre: r.get(12)?,
        duration_seconds: r.get(13)?,
        format: r.get(14)?,
        sample_rate: r.get(15)?,
        bits_per_sample: r.get(16)?,
        bitrate_kbps: r.get(17)?,
        channels: r.get(18)?,
        is_lossless: r.get::<_, i32>(19)? != 0,
        is_hi_res: r.get::<_, i32>(20)? != 0,
        has_embedded_cover: r.get::<_, i32>(21)? != 0,
        replaygain_track_gain: r.get(22)?,
        replaygain_track_peak: r.get(23)?,
        replaygain_album_gain: r.get(24)?,
        replaygain_album_peak: r.get(25)?,
        size_bytes: r.get(26)?,
        modified_utc: r.get(27)?,
    })
}

pub fn matches_radio_filter(
    track: &TrackRecord,
    filter: &RadioFilter,
    favorites: &HashSet<String>,
) -> bool {
    if filter.hi_res && !track.is_hi_res {
        return false;
    }
    if filter.favorites && !favorites.contains(&track.id) {
        return false;
    }

    if let Some(genres) = &filter.genres {
        if !genres.is_empty() && !matches_any_genre(track.genre.as_deref(), genres) {
            return false;
        }
    }
    if let Some(years) = &filter.years {
        if !years.is_empty() && !years.iter().any(|y| y.contains(track.year)) {
            return false;
        }
    }
    if let Some(formats) = &filter.formats {
        if !formats.is_empty()
            && !formats
                .iter()
                .any(|f| f.eq_ignore_ascii_case(&track.format))
        {
            return false;
        }
    }
    if let Some(artists) = &filter.artists {
        if !artists.is_empty()
            && !artists.iter().any(|a| {
                a.eq_ignore_ascii_case(&track.artist) || a.eq_ignore_ascii_case(&track.album_artist)
            })
        {
            return false;
        }
    }
    if let Some(albums) = &filter.albums {
        if !albums.is_empty()
            && !albums
                .iter()
                .any(|a| a.eq_ignore_ascii_case(&track.album) || a == &track.album_id)
        {
            return false;
        }
    }
    if let Some(searches) = &filter.searches {
        if !searches.is_empty() && !matches_any_search(track, searches) {
            return false;
        }
    }

    if let Some(ex_genres) = &filter.exclude_genres {
        if matches_any_genre(track.genre.as_deref(), ex_genres) {
            return false;
        }
    }
    if let Some(ex_years) = &filter.exclude_years {
        if ex_years.iter().any(|y| y.contains(track.year)) {
            return false;
        }
    }
    if let Some(ex_formats) = &filter.exclude_formats {
        if ex_formats
            .iter()
            .any(|f| f.eq_ignore_ascii_case(&track.format))
        {
            return false;
        }
    }
    if let Some(ex_artists) = &filter.exclude_artists {
        if ex_artists.iter().any(|a| {
            a.eq_ignore_ascii_case(&track.artist) || a.eq_ignore_ascii_case(&track.album_artist)
        }) {
            return false;
        }
    }
    if let Some(ex_albums) = &filter.exclude_albums {
        if ex_albums
            .iter()
            .any(|a| a.eq_ignore_ascii_case(&track.album) || a == &track.album_id)
        {
            return false;
        }
    }
    if let Some(ex_searches) = &filter.exclude_searches {
        if matches_any_search(track, ex_searches) {
            return false;
        }
    }

    true
}

pub fn split_track_genres(raw: &str) -> impl Iterator<Item = &str> {
    raw.split([';', '/', ',', '|'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn matches_any_genre(track_genre: Option<&str>, targets: &[String]) -> bool {
    let Some(raw) = track_genre else {
        return false;
    };
    split_track_genres(raw).any(|g| targets.iter().any(|t| t.eq_ignore_ascii_case(g)))
}

fn matches_any_search(track: &TrackRecord, queries: &[String]) -> bool {
    let haystack = format!(
        "{} {} {} {}",
        track.title.to_lowercase(),
        track.artist.to_lowercase(),
        track.album.to_lowercase(),
        track.genre.as_deref().unwrap_or("").to_lowercase()
    );
    queries
        .iter()
        .any(|q| haystack.contains(&q.to_lowercase()))
}

pub fn normalize_path(path: &Path) -> String {
    std::fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .to_string()
}

pub fn path_key(path: &str) -> String {
    if cfg!(windows) {
        path.to_lowercase()
    } else {
        path.to_string()
    }
}

pub fn album_key(album_artist: &str, album: &str) -> String {
    format!(
        "{}::{}",
        album_artist.trim().to_lowercase(),
        album.trim().to_lowercase()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::radio::YearRange;

    #[test]
    fn radio_pool_filters_and_excludes() {
        let db = LibraryDb::open_in_memory().unwrap();
        let folder = db.add_folder(Path::new("/music")).unwrap();

        let make = |id: &str, title: &str, genre: &str, year: i32, format: &str, hi_res: bool| {
            TrackRecord {
                id: id.into(),
                path: format!("/music/{id}.{format}"),
                path_key: format!("/music/{id}.{format}"),
                folder_id: folder.id.clone(),
                title: title.into(),
                artist: "Miles Davis".into(),
                album_artist: "Miles Davis".into(),
                album: "Kind of Blue".into(),
                album_id: album_key("Miles Davis", "Kind of Blue"),
                track_number: Some(1),
                disc_number: Some(1),
                year: Some(year),
                genre: Some(genre.into()),
                duration_seconds: 327.0,
                format: format.into(),
                sample_rate: if hi_res { 96000 } else { 44100 },
                bits_per_sample: Some(if hi_res { 24 } else { 16 }),
                bitrate_kbps: Some(900),
                channels: 2,
                is_lossless: format == "flac",
                is_hi_res: hi_res,
                has_embedded_cover: false,
                replaygain_track_gain: None,
                replaygain_track_peak: None,
                replaygain_album_gain: None,
                replaygain_album_peak: None,
                size_bytes: 1024,
                modified_utc: 1,
            }
        };

        db.upsert_track(&make("t1", "Blue in Green", "Jazz", 1959, "flac", true))
            .unwrap();
        db.upsert_track(&make("t2", "Live at Plugged Nickel", "Jazz", 1965, "flac", false))
            .unwrap();
        db.upsert_track(&make("t3", "Ambient 1", "Ambient", 1978, "mp3", false))
            .unwrap();

        let filter = RadioFilter {
            genres: Some(vec!["Jazz".into(), "Ambient".into()]),
            years: Some(vec![YearRange { from: 1950, to: 1969 }]),
            exclude_searches: Some(vec!["Live".into()]),
            ..Default::default()
        };
        assert_eq!(filter.describe(), "Jazz or Ambient · 1950-1969 · not Live");

        let pool = db.radio_pool(&filter).unwrap();
        assert_eq!(pool.len(), 1);
        assert_eq!(pool[0].id, "t1");
    }

    #[test]
    fn scan_adds_skips_unchanged_removes_deleted_and_records_corrupt_issues() {
        let tmp = tempfile::tempdir().unwrap();
        let album_dir = tmp.path().join("Artist").join("Album");
        std::fs::create_dir_all(&album_dir).unwrap();

        let good = album_dir.join("01 - Good.wav");
        crate::tags::test_helpers::write_test_wav(&good, 44_100, 16, 2, 22_050);
        let bad = album_dir.join("02 - Broken.flac");
        std::fs::write(&bad, b"garbage flac data").unwrap();

        let db = LibraryDb::open(&tmp.path().join("library.db")).unwrap();
        db.add_folder(tmp.path()).unwrap();

        let r1 = db.scan_all_folders().unwrap();
        assert_eq!(r1.folders_scanned, 1);
        assert_eq!(r1.tracks_added, 1);
        assert_eq!(r1.issues_recorded, 1);
        assert_eq!(db.list_tracks(10).unwrap().len(), 1);
        assert_eq!(db.list_scan_issues().unwrap()[0].kind, "unreadable");

        // Second scan skips unchanged valid file
        std::fs::remove_file(&bad).unwrap();
        let r2 = db.scan_all_folders().unwrap();
        assert_eq!(r2.tracks_added, 0);
        assert_eq!(r2.tracks_updated, 0);
        assert_eq!(r2.issues_recorded, 0);

        // Removing the valid file deletes it from DB
        std::fs::remove_file(&good).unwrap();
        let r3 = db.scan_all_folders().unwrap();
        assert_eq!(r3.tracks_removed, 1);
        assert!(db.list_tracks(10).unwrap().is_empty());
    }

    #[test]
    fn missing_folder_is_recorded_as_scan_issue() {
        let tmp = tempfile::tempdir().unwrap();
        let vanished = tmp.path().join("vanished");
        std::fs::create_dir_all(&vanished).unwrap();
        let db = LibraryDb::open_in_memory().unwrap();
        db.add_folder(&vanished).unwrap();
        std::fs::remove_dir_all(&vanished).unwrap();

        let report = db.scan_all_folders().unwrap();
        assert_eq!(report.folders_scanned, 0);
        assert_eq!(report.issues_recorded, 1);
        assert_eq!(db.list_scan_issues().unwrap()[0].kind, "folder_missing");
    }

    #[test]
    fn playlists_and_favorites_happy_and_unhappy_paths() {
        let db = LibraryDb::open_in_memory().unwrap();
        assert!(db.create_playlist("   ").is_err());
        let pl = db.create_playlist("Late Night").unwrap();
        assert_eq!(pl.name, "Late Night");
        assert!(db.create_playlist("late night").is_err());

        // Toggling favorite on missing track errors
        assert!(matches!(
            db.toggle_favorite("nonexistent-id"),
            Err(Error::NotFound(_))
        ));

        let folder = db.add_folder(Path::new("/music")).unwrap();
        let track = TrackRecord {
            id: "track-1".into(),
            path: "/music/a.flac".into(),
            path_key: "/music/a.flac".into(),
            folder_id: folder.id,
            title: "Song".into(),
            artist: "Artist".into(),
            album_artist: "Artist".into(),
            album: "Album".into(),
            album_id: album_key("Artist", "Album"),
            track_number: Some(1),
            disc_number: Some(1),
            year: Some(2020),
            genre: Some("Electronic".into()),
            duration_seconds: 180.0,
            format: "flac".into(),
            sample_rate: 44100,
            bits_per_sample: Some(16),
            bitrate_kbps: Some(800),
            channels: 2,
            is_lossless: true,
            is_hi_res: false,
            has_embedded_cover: false,
            replaygain_track_gain: None,
            replaygain_track_peak: None,
            replaygain_album_gain: None,
            replaygain_album_peak: None,
            size_bytes: 500,
            modified_utc: 1,
        };
        db.upsert_track(&track).unwrap();
        assert!(db.toggle_favorite("track-1").unwrap());
        assert!(!db.toggle_favorite("track-1").unwrap());
    }

    #[test]
    fn add_folder_is_idempotent_and_remove_folder_cascades_tracks() {
        let tmp = tempfile::tempdir().unwrap();
        let music_dir = tmp.path().join("lib");
        std::fs::create_dir_all(&music_dir).unwrap();
        crate::tags::test_helpers::write_test_wav(&music_dir.join("a.wav"), 44_100, 16, 2, 4_410);

        let db = LibraryDb::open_in_memory().unwrap();
        let f1 = db.add_folder(&music_dir).unwrap();
        let f2 = db.add_folder(&music_dir).unwrap();
        assert_eq!(f1.id, f2.id);
        assert_eq!(db.list_folders().unwrap().len(), 1);

        db.scan_all_folders().unwrap();
        assert_eq!(db.list_tracks(10).unwrap().len(), 1);

        // Remove by ID cascades tracks
        assert!(db.remove_folder(&f1.id).unwrap());
        assert!(db.list_folders().unwrap().is_empty());
        assert!(db.list_tracks(10).unwrap().is_empty());
        assert!(!db.remove_folder(&f1.id).unwrap());

        // Re-add, scan, then remove by path cascades tracks too
        db.add_folder(&music_dir).unwrap();
        db.scan_all_folders().unwrap();
        assert_eq!(db.list_tracks(10).unwrap().len(), 1);
        assert!(db.remove_folder(music_dir.to_str().unwrap()).unwrap());
        assert!(db.list_tracks(10).unwrap().is_empty());
    }

    #[test]
    fn rescan_updates_modified_file_preserving_track_id_and_ignores_non_audio() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("Artist").join("Album");
        std::fs::create_dir_all(&dir).unwrap();

        let wav = dir.join("song.wav");
        crate::tags::test_helpers::write_test_wav(&wav, 44_100, 16, 2, 22_050);
        std::fs::write(dir.join("notes.txt"), b"liner notes").unwrap();
        std::fs::write(dir.join("cover.jpg"), b"not scanned as audio").unwrap();
        std::fs::write(dir.join("album.nfo"), b"info").unwrap();

        let db = LibraryDb::open_in_memory().unwrap();
        db.add_folder(tmp.path()).unwrap();

        let r1 = db.scan_all_folders().unwrap();
        assert_eq!(r1.tracks_added, 1);
        assert_eq!(r1.tracks_updated, 0);
        assert_eq!(r1.issues_recorded, 0);

        let before = db.list_tracks(10).unwrap();
        assert_eq!(before.len(), 1);
        assert!(!before[0].is_hi_res);
        let original_id = before[0].id.clone();

        // Replace with a larger 96 kHz / 24-bit file at the same path
        crate::tags::test_helpers::write_test_wav(&wav, 96_000, 24, 2, 48_000);
        let r2 = db.scan_all_folders().unwrap();
        assert_eq!(r2.tracks_added, 0);
        assert_eq!(r2.tracks_updated, 1);
        assert_eq!(r2.tracks_removed, 0);
        assert_eq!(r2.issues_recorded, 0);

        let after = db.list_tracks(10).unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].id, original_id);
        assert_eq!(after[0].sample_rate, 96_000);
        assert_eq!(after[0].bits_per_sample, Some(24));
        assert!(after[0].is_hi_res);
    }

    #[test]
    fn scan_multiple_folders_is_isolated_per_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let folder_a = tmp.path().join("folder_a");
        let folder_b = tmp.path().join("folder_b");
        std::fs::create_dir_all(&folder_a).unwrap();
        std::fs::create_dir_all(&folder_b).unwrap();

        let file_a = folder_a.join("a.wav");
        let file_b = folder_b.join("b.wav");
        crate::tags::test_helpers::write_test_wav(&file_a, 44_100, 16, 2, 4_410);
        crate::tags::test_helpers::write_test_wav(&file_b, 44_100, 16, 2, 4_410);

        let db = LibraryDb::open_in_memory().unwrap();
        db.add_folder(&folder_a).unwrap();
        db.add_folder(&folder_b).unwrap();

        let r1 = db.scan_all_folders().unwrap();
        assert_eq!(r1.folders_scanned, 2);
        assert_eq!(r1.tracks_added, 2);

        std::fs::remove_file(&file_a).unwrap();
        let r2 = db.scan_all_folders().unwrap();
        assert_eq!(r2.tracks_removed, 1);
        let remaining = db.list_tracks(10).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].title, "b");

        let folders = db.list_folders().unwrap();
        assert_eq!(folders.iter().find(|f| f.path.ends_with("folder_a")).unwrap().track_count, 0);
        assert_eq!(folders.iter().find(|f| f.path.ends_with("folder_b")).unwrap().track_count, 1);
    }

    #[test]
    fn list_albums_aggregates_and_list_album_tracks_sorts_by_disc_track_title() {
        let db = LibraryDb::open_in_memory().unwrap();
        let folder = db.add_folder(Path::new("/music")).unwrap();
        let aid = album_key("Pink Floyd", "The Wall");

        let mk = |id: &str, title: &str, disc: Option<i32>, num: Option<i32>, dur: f64, hi_res: bool| TrackRecord {
            id: id.into(),
            path: format!("/music/{id}.flac"),
            path_key: format!("/music/{id}.flac"),
            folder_id: folder.id.clone(),
            title: title.into(),
            artist: "Pink Floyd".into(),
            album_artist: "Pink Floyd".into(),
            album: "The Wall".into(),
            album_id: aid.clone(),
            track_number: num,
            disc_number: disc,
            year: Some(1979),
            genre: Some("Rock".into()),
            duration_seconds: dur,
            format: "flac".into(),
            sample_rate: if hi_res { 96_000 } else { 44_100 },
            bits_per_sample: Some(if hi_res { 24 } else { 16 }),
            bitrate_kbps: Some(900),
            channels: 2,
            is_lossless: true,
            is_hi_res: hi_res,
            has_embedded_cover: false,
            replaygain_track_gain: None,
            replaygain_track_peak: None,
            replaygain_album_gain: None,
            replaygain_album_peak: None,
            size_bytes: 100,
            modified_utc: 1,
        };

        db.upsert_track(&mk("d2t1", "Hey You", Some(2), Some(1), 280.0, true)).unwrap();
        db.upsert_track(&mk("d1t2", "The Thin Ice", Some(1), Some(2), 147.0, false)).unwrap();
        db.upsert_track(&mk("d1t1", "In the Flesh?", Some(1), Some(1), 199.0, false)).unwrap();

        let albums = db.list_albums().unwrap();
        assert_eq!(albums.len(), 1);
        assert_eq!(albums[0].track_count, 3);
        assert!((albums[0].duration_seconds - 626.0).abs() < 0.01);
        assert!(albums[0].is_hi_res);
        assert_eq!(albums[0].year, Some(1979));

        let ordered: Vec<String> = db
            .list_album_tracks(&aid)
            .unwrap()
            .into_iter()
            .map(|t| t.id)
            .collect();
        assert_eq!(ordered, vec!["d1t1", "d1t2", "d2t1"]);
        assert!(db.list_album_tracks("unknown::album").unwrap().is_empty());
    }

    #[test]
    fn find_track_by_id_path_and_limit() {
        let db = LibraryDb::open_in_memory().unwrap();
        let folder = db.add_folder(Path::new("/music")).unwrap();
        for (id, title) in [("id-a", "Alpha"), ("id-b", "Beta"), ("id-c", "Gamma")] {
            let p = format!("/Music/{title}.flac");
            let t = TrackRecord {
                id: id.into(),
                path: p.clone(),
                path_key: path_key(&p),
                folder_id: folder.id.clone(),
                title: title.into(),
                artist: "Artist".into(),
                album_artist: "Artist".into(),
                album: "Album".into(),
                album_id: album_key("Artist", "Album"),
                track_number: None,
                disc_number: None,
                year: None,
                genre: None,
                duration_seconds: 100.0,
                format: "flac".into(),
                sample_rate: 44_100,
                bits_per_sample: Some(16),
                bitrate_kbps: None,
                channels: 2,
                is_lossless: true,
                is_hi_res: false,
                has_embedded_cover: false,
                replaygain_track_gain: None,
                replaygain_track_peak: None,
                replaygain_album_gain: None,
                replaygain_album_peak: None,
                size_bytes: 10,
                modified_utc: 1,
            };
            db.upsert_track(&t).unwrap();
        }

        assert_eq!(db.list_tracks(2).unwrap().len(), 2);
        assert_eq!(db.find_track("id-b").unwrap().unwrap().title, "Beta");
        assert_eq!(db.find_track("/Music/Alpha.flac").unwrap().unwrap().id, "id-a");
        if cfg!(windows) {
            assert_eq!(db.find_track("/music/alpha.flac").unwrap().unwrap().id, "id-a");
        }
        assert!(db.find_track("missing").unwrap().is_none());
    }

    #[test]
    fn radio_pool_full_filter_matrix_and_exclude_precedence() {
        let db = LibraryDb::open_in_memory().unwrap();
        let folder = db.add_folder(Path::new("/music")).unwrap();

        let mk = |id: &str, artist: &str, album: &str, genre: &str, year: i32, fmt: &str, hi_res: bool| TrackRecord {
            id: id.into(),
            path: format!("/music/{id}.{fmt}"),
            path_key: format!("/music/{id}.{fmt}"),
            folder_id: folder.id.clone(),
            title: format!("Title {id}"),
            artist: artist.into(),
            album_artist: artist.into(),
            album: album.into(),
            album_id: album_key(artist, album),
            track_number: Some(1),
            disc_number: Some(1),
            year: Some(year),
            genre: Some(genre.into()),
            duration_seconds: 200.0,
            format: fmt.into(),
            sample_rate: if hi_res { 96_000 } else { 44_100 },
            bits_per_sample: Some(if hi_res { 24 } else { 16 }),
            bitrate_kbps: Some(900),
            channels: 2,
            is_lossless: fmt == "flac",
            is_hi_res: hi_res,
            has_embedded_cover: false,
            replaygain_track_gain: None,
            replaygain_track_peak: None,
            replaygain_album_gain: None,
            replaygain_album_peak: None,
            size_bytes: 100,
            modified_utc: 1,
        };

        db.upsert_track(&mk("t1", "Miles Davis", "Kind of Blue", "Jazz; Modal", 1959, "flac", true)).unwrap();
        db.upsert_track(&mk("t2", "Bill Evans", "Waltz for Debby", "Jazz / Acoustic", 1961, "mp3", false)).unwrap();
        db.upsert_track(&mk("t3", "Brian Eno", "Music for Airports", "Ambient | Electronic", 1978, "flac", false)).unwrap();
        db.toggle_favorite("t2").unwrap();

        // Empty filter = whole library
        assert_eq!(db.radio_pool(&RadioFilter::default()).unwrap().len(), 3);

        // Multi-genre delimiter splitting (case-insensitive)
        let pool = db.radio_pool(&RadioFilter {
            genres: Some(vec!["modal".into(), "electronic".into()]),
            ..Default::default()
        }).unwrap();
        assert_eq!(pool.len(), 2);

        // Hi-Res only
        let pool = db.radio_pool(&RadioFilter { hi_res: true, ..Default::default() }).unwrap();
        assert_eq!(pool.len(), 1);
        assert_eq!(pool[0].id, "t1");

        // Favorites only
        let pool = db.radio_pool(&RadioFilter { favorites: true, ..Default::default() }).unwrap();
        assert_eq!(pool.len(), 1);
        assert_eq!(pool[0].id, "t2");

        // Artist + Album + Format filters
        let pool = db.radio_pool(&RadioFilter {
            artists: Some(vec!["brian eno".into()]),
            albums: Some(vec!["Music for Airports".into()]),
            formats: Some(vec!["FLAC".into()]),
            ..Default::default()
        }).unwrap();
        assert_eq!(pool.len(), 1);
        assert_eq!(pool[0].id, "t3");

        // Exclude always overrides include
        let pool = db.radio_pool(&RadioFilter {
            genres: Some(vec!["Jazz".into()]),
            exclude_artists: Some(vec!["Miles Davis".into()]),
            ..Default::default()
        }).unwrap();
        assert_eq!(pool.len(), 1);
        assert_eq!(pool[0].id, "t2");

        // Exclude genres, formats, years, albums
        let pool = db.radio_pool(&RadioFilter {
            exclude_genres: Some(vec!["Ambient".into()]),
            exclude_formats: Some(vec!["mp3".into()]),
            ..Default::default()
        }).unwrap();
        assert_eq!(pool.len(), 1);
        assert_eq!(pool[0].id, "t1");

        let pool = db.radio_pool(&RadioFilter {
            exclude_years: Some(vec![YearRange { from: 1950, to: 1970 }]),
            ..Default::default()
        }).unwrap();
        assert_eq!(pool.len(), 1);
        assert_eq!(pool[0].id, "t3");

        let pool = db.radio_pool(&RadioFilter {
            exclude_albums: Some(vec!["Kind of Blue".into(), "Waltz for Debby".into()]),
            ..Default::default()
        }).unwrap();
        assert_eq!(pool.len(), 1);
        assert_eq!(pool[0].id, "t3");
    }

    #[test]
    fn database_persists_across_reopen() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("library.db");
        let music_dir = tmp.path().join("music");
        std::fs::create_dir_all(&music_dir).unwrap();
        crate::tags::test_helpers::write_test_wav(&music_dir.join("song.wav"), 44_100, 16, 2, 4_410);

        let track_id = {
            let db = LibraryDb::open(&db_path).unwrap();
            db.add_folder(&music_dir).unwrap();
            db.scan_all_folders().unwrap();
            db.create_playlist("Favorites Mix").unwrap();
            let id = db.list_tracks(10).unwrap()[0].id.clone();
            db.toggle_favorite(&id).unwrap();
            id
        };

        let reopened = LibraryDb::open(&db_path).unwrap();
        let stats = reopened.stats().unwrap();
        assert_eq!(stats.folders, 1);
        assert_eq!(stats.tracks, 1);
        assert_eq!(stats.albums, 1);
        assert_eq!(stats.playlists, 1);
        assert_eq!(stats.favorites, 1);
        assert!(reopened.list_favorite_ids().unwrap().contains(&track_id));
    }

    #[test]
    fn playlist_entries_favorite_tracks_and_album_representative_path_work() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("alb");
        std::fs::create_dir_all(&dir).unwrap();
        crate::tags::test_helpers::write_test_wav(&dir.join("01.wav"), 44_100, 16, 2, 44_100);
        crate::tags::test_helpers::write_test_wav(&dir.join("02.wav"), 44_100, 16, 2, 88_200);

        let db = LibraryDb::open_in_memory().unwrap();
        db.add_folder(&dir).unwrap();
        db.scan_all_folders().unwrap();

        let tracks = db.list_tracks(10).unwrap();
        assert_eq!(tracks.len(), 2);

        let albums = db.list_albums().unwrap();
        assert_eq!(albums.len(), 1);
        assert!(!albums[0].representative_path.is_empty());

        let pl = db.create_playlist("Night Drive").unwrap();
        db.add_track_to_playlist(&pl.id, &tracks[1]).unwrap();
        db.add_track_to_playlist(&pl.id, &tracks[0]).unwrap();

        let pls = db.list_playlists().unwrap();
        assert_eq!(pls.len(), 1);
        assert_eq!(pls[0].track_count, 2);
        assert!(pls[0].duration_seconds > 2.5);

        let pl_tracks = db.list_playlist_tracks(&pl.id).unwrap();
        assert_eq!(pl_tracks.len(), 2);
        assert_eq!(pl_tracks[0].id, tracks[1].id);
        assert_eq!(pl_tracks[1].id, tracks[0].id);

        let entries = db.list_playlist_track_entries(&pl.id).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].0, 0);
        assert_eq!(entries[0].1.id, tracks[1].id);
        assert_eq!(entries[1].0, 1);
        assert_eq!(entries[1].1.id, tracks[0].id);

        db.move_playlist_entry(&pl.id, 1, 0).unwrap();
        let moved_entries = db.list_playlist_track_entries(&pl.id).unwrap();
        assert_eq!(moved_entries[0].1.id, tracks[0].id);
        assert_eq!(moved_entries[1].1.id, tracks[1].id);

        assert!(db.remove_playlist_entry(&pl.id, moved_entries[0].0).unwrap());
        let after_rm = db.list_playlist_track_entries(&pl.id).unwrap();
        assert_eq!(after_rm.len(), 1);
        assert_eq!(after_rm[0].0, 0);
        assert_eq!(after_rm[0].1.id, tracks[1].id);

        db.toggle_favorite(&tracks[0].id).unwrap();
        db.toggle_favorite(&tracks[1].id).unwrap();
        assert_eq!(db.list_favorite_tracks().unwrap().len(), 2);

        db.toggle_favorite(&tracks[0].id).unwrap();
        let remaining = db.list_favorite_tracks().unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, tracks[1].id);

        // Saving queue as playlist creates & replaces cleanly
        let saved = db.save_queue_as_playlist("Road Trip", &tracks).unwrap();
        assert_eq!(saved.track_count, 2);
        let replaced = db
            .save_queue_as_playlist("road trip", &tracks[..1])
            .unwrap();
        assert_eq!(replaced.id, saved.id);
        assert_eq!(replaced.track_count, 1);
        assert_eq!(db.list_playlist_tracks(&saved.id).unwrap().len(), 1);
        assert!(db.save_queue_as_playlist("   ", &tracks).is_err());
    }

    #[test]
    fn scan_all_folders_with_progress_reports_every_audio_file() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("prog");
        std::fs::create_dir_all(&dir).unwrap();
        crate::tags::test_helpers::write_test_wav(&dir.join("alpha.wav"), 44_100, 16, 2, 44_100);
        crate::tags::test_helpers::write_test_wav(&dir.join("beta.wav"), 44_100, 16, 2, 44_100);
        std::fs::write(dir.join("notes.txt"), b"ignore me").unwrap();

        let db = LibraryDb::open_in_memory().unwrap();
        db.add_folder(&dir).unwrap();
        let mut events = Vec::new();
        let report = db
            .scan_all_folders_with_progress(|p| events.push(p))
            .unwrap();
        assert_eq!(report.tracks_added, 2);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].folder_index, 1);
        assert_eq!(events[0].folder_count, 1);
        assert_eq!(events[0].files_scanned, 1);
        assert_eq!(events[1].files_scanned, 2);
        assert_eq!(events[1].tracks_added, 2);
        assert!(events.iter().any(|e| e.current_file == "alpha.wav"));
        assert!(events.iter().any(|e| e.current_file == "beta.wav"));
    }
}
