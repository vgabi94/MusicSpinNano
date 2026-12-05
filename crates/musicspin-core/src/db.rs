use std::collections::HashSet;
use std::path::Path;

use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use walkdir::WalkDir;

use crate::radio::RadioFilter;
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
    pub is_lossless: bool,
    pub is_hi_res: bool,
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
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaylistSummary {
    pub id: String,
    pub name: String,
    pub track_count: i64,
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
}

pub struct LibraryDb {
    conn: Connection,
}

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
                    is_lossless INTEGER NOT NULL DEFAULT 0,
                    is_hi_res INTEGER NOT NULL DEFAULT 0,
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
                bits_per_sample, is_lossless, is_hi_res, size_bytes, modified_utc
            ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9,
                ?10, ?11, ?12, ?13, ?14, ?15, ?16,
                ?17, ?18, ?19, ?20, ?21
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
                is_lossless = excluded.is_lossless,
                is_hi_res = excluded.is_hi_res,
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
                i32::from(track.is_lossless),
                i32::from(track.is_hi_res),
                track.size_bytes,
                track.modified_utc,
            ],
        )?;
        Ok(())
    }

    pub fn scan_all_folders(&self) -> Result<ScanReport> {
        let folders = self.list_folders()?;
        let mut report = ScanReport {
            folders_scanned: 0,
            tracks_added: 0,
            tracks_updated: 0,
            tracks_removed: 0,
        };

        for folder in folders {
            let root = Path::new(&folder.path);
            if !root.exists() {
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
                let path_str = normalize_path(entry.path());
                let path_key = path_key(&path_str);
                seen_keys.insert(path_key.clone());

                let Ok(meta) = entry.metadata() else {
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
                        params![path_key],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .optional()?;

                if let Some((_, old_size, old_mtime)) = &existing {
                    if *old_size == size_bytes && *old_mtime == modified_utc {
                        continue;
                    }
                    report.tracks_updated += 1;
                } else {
                    report.tracks_added += 1;
                }

                let title = entry
                    .path()
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("Unknown")
                    .to_string();
                let album = entry
                    .path()
                    .parent()
                    .and_then(|p| p.file_name())
                    .and_then(|s| s.to_str())
                    .unwrap_or("Unknown Album")
                    .to_string();
                let artist = entry
                    .path()
                    .parent()
                    .and_then(|p| p.parent())
                    .and_then(|p| p.file_name())
                    .and_then(|s| s.to_str())
                    .unwrap_or("Unknown Artist")
                    .to_string();
                let is_lossless = matches!(ext.as_str(), "flac" | "wav" | "aiff" | "aif" | "wv" | "alac" | "dsf" | "dff");

                let record = TrackRecord {
                    id: existing
                        .map(|(id, _, _)| id)
                        .unwrap_or_else(|| Uuid::now_v7().to_string()),
                    path: path_str,
                    path_key,
                    folder_id: folder.id.clone(),
                    title,
                    artist: artist.clone(),
                    album_artist: artist.clone(),
                    album: album.clone(),
                    album_id: album_key(&artist, &album),
                    track_number: None,
                    disc_number: None,
                    year: None,
                    genre: None,
                    duration_seconds: 0.0,
                    format: ext,
                    sample_rate: 44100,
                    bits_per_sample: None,
                    is_lossless,
                    is_hi_res: false,
                    size_bytes,
                    modified_utc,
                };
                self.upsert_track(&record)?;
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

    pub fn list_tracks(&self, limit: usize) -> Result<Vec<TrackRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, path, path_key, folder_id, title, artist, album_artist, album, album_id,
                    track_number, disc_number, year, genre, duration_seconds, format, sample_rate,
                    bits_per_sample, is_lossless, is_hi_res, size_bytes, modified_utc
             FROM tracks
             ORDER BY album_artist COLLATE NOCASE, album COLLATE NOCASE, disc_number, track_number, title COLLATE NOCASE
             LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], map_track)?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    pub fn list_albums(&self) -> Result<Vec<AlbumSummary>> {
        let mut stmt = self.conn.prepare(
            "SELECT album_id, album, album_artist, MAX(year), MAX(genre),
                    COUNT(*), COALESCE(SUM(duration_seconds), 0), MAX(is_hi_res)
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
        })
    }

    pub fn list_playlists(&self) -> Result<Vec<PlaylistSummary>> {
        let mut stmt = self.conn.prepare(
            "SELECT p.id, p.name, COUNT(e.position)
             FROM playlists p
             LEFT JOIN playlist_entries e ON e.playlist_id = p.id
             GROUP BY p.id
             ORDER BY p.name COLLATE NOCASE",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(PlaylistSummary {
                id: r.get(0)?,
                name: r.get(1)?,
                track_count: r.get(2)?,
            })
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
        is_lossless: r.get::<_, i32>(17)? != 0,
        is_hi_res: r.get::<_, i32>(18)? != 0,
        size_bytes: r.get(19)?,
        modified_utc: r.get(20)?,
    })
}

fn matches_radio_filter(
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

fn matches_any_genre(track_genre: Option<&str>, targets: &[String]) -> bool {
    let Some(raw) = track_genre else {
        return false;
    };
    raw.split([';', '/', ',', '|'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .any(|g| targets.iter().any(|t| t.eq_ignore_ascii_case(g)))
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
    format!("{}::{}", album_artist.trim().to_lowercase(), album.trim().to_lowercase())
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
                is_lossless: format == "flac",
                is_hi_res: hi_res,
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
}
