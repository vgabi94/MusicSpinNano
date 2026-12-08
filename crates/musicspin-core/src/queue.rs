use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::db::{LibraryDb, TrackRecord};
use crate::ipc::resolve_targets;
use crate::playback::engine::PlaybackEngine;
use crate::radio::RadioFilter;
use crate::Result;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum QueueSource {
    Playlist(String),
    Album(String),
    Radio,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueueEntry {
    pub track_id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration_seconds: f64,
    pub is_radio_pick: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueueState {
    pub source: QueueSource,
    pub radio_filter: Option<RadioFilter>,
    pub entries: Vec<QueueEntry>,
    pub current_index: Option<usize>,
    pub shuffle: bool,
}

impl Default for QueueState {
    fn default() -> Self {
        Self {
            source: QueueSource::Playlist("Queue".to_string()),
            radio_filter: None,
            entries: Vec::new(),
            current_index: None,
            shuffle: false,
        }
    }
}

impl QueueState {
    pub fn is_radio(&self) -> bool {
        matches!(self.source, QueueSource::Radio)
    }

    pub fn effective_shuffle_enabled(&self) -> bool {
        !self.is_radio() && self.shuffle
    }
}

/// A single persisted entry inside `<data_dir>/queue.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PersistedQueueItem {
    #[serde(default)]
    pub track_id: String,
    pub path: String,
}

/// Persistent playback queue snapshot saved to `<data_dir>/queue.json` so GUI and CLI
/// sessions can restore the active queue, current track, and playback position across restarts.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct PersistedQueue {
    pub schema_version: u32,
    pub items: Vec<PersistedQueueItem>,
    pub current_index: Option<usize>,
    pub position_seconds: f64,
    pub shuffle: bool,
}

impl Default for PersistedQueue {
    fn default() -> Self {
        Self {
            schema_version: 1,
            items: Vec::new(),
            current_index: None,
            position_seconds: 0.0,
            shuffle: false,
        }
    }
}

impl PersistedQueue {
    pub fn from_engine(engine: &mut PlaybackEngine) -> Self {
        let status = engine.status();
        let visible = engine.visible_queue();
        let items: Vec<PersistedQueueItem> = if status.is_radio {
            status
                .current_track
                .as_ref()
                .map(|t| {
                    vec![PersistedQueueItem {
                        track_id: t.id.clone(),
                        path: t.path.clone(),
                    }]
                })
                .unwrap_or_default()
        } else {
            visible
                .into_iter()
                .filter(|(_, is_radio_pick)| !*is_radio_pick)
                .map(|(t, _)| PersistedQueueItem {
                    track_id: t.id,
                    path: t.path,
                })
                .collect()
        };
        let current_index = if items.is_empty() {
            None
        } else if status.is_radio {
            Some(0)
        } else {
            status
                .current_index
                .map(|i| i.min(items.len().saturating_sub(1)))
        };
        Self {
            schema_version: 1,
            items,
            current_index,
            position_seconds: status.position_seconds.max(0.0),
            shuffle: status.shuffle,
        }
    }

    pub fn load(path: &Path) -> Result<Option<Self>> {
        if !path.exists() {
            return Ok(None);
        }
        let raw = std::fs::read_to_string(path)?;
        let parsed: Self = serde_json::from_str(&raw)?;
        Ok(Some(parsed))
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
        let json = serde_json::to_string_pretty(self)?;
        std::fs::write(&tmp, json)?;
        if path.exists() {
            let _ = std::fs::remove_file(path);
        }
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    /// Resolves persisted entries against `db` (falling back to existing direct file paths),
    /// skipping missing files and remapping `current_index` cleanly.
    pub fn resolve_tracks(&self, db: &LibraryDb) -> (Vec<TrackRecord>, Option<usize>) {
        let mut tracks = Vec::with_capacity(self.items.len());
        let mut mapped_current: Option<usize> = None;

        for (orig_idx, item) in self.items.iter().enumerate() {
            let target = if !item.track_id.is_empty() && !item.track_id.starts_with("direct:") {
                item.track_id.as_str()
            } else {
                item.path.as_str()
            };
            let resolved = resolve_targets(db, &[target.to_string()])
                .ok()
                .and_then(|mut v| v.pop())
                .or_else(|| {
                    if target != item.path.as_str() && !item.path.is_empty() {
                        resolve_targets(db, &[item.path.clone()])
                            .ok()
                            .and_then(|mut v| v.pop())
                    } else {
                        None
                    }
                });
            if let Some(track) = resolved {
                let new_idx = tracks.len();
                if self.current_index == Some(orig_idx) {
                    mapped_current = Some(new_idx);
                }
                tracks.push(track);
            }
        }

        if tracks.is_empty() {
            return (tracks, None);
        }
        let final_idx = mapped_current.or_else(|| {
            self.current_index
                .map(|i| i.min(tracks.len().saturating_sub(1)))
        });
        (tracks, final_idx)
    }

    /// Restores this persisted queue into `engine` (paused or playing, seeking to the saved
    /// position). Returns `true` if at least one track was restored.
    pub fn restore_into_engine(
        &self,
        db: &LibraryDb,
        engine: &mut PlaybackEngine,
        auto_play: bool,
    ) -> Result<bool> {
        let (tracks, current_idx) = self.resolve_tracks(db);
        if tracks.is_empty() {
            return Ok(false);
        }
        engine.set_shuffle(self.shuffle);
        let start = current_idx.unwrap_or(0);
        engine.load_queue(tracks, start, auto_play)?;
        if self.position_seconds > 0.25 {
            let _ = engine.seek(self.position_seconds);
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::audio::output::NullAudioProvider;

    fn write_wav(path: &Path) {
        let sample_rate: u32 = 44_100;
        let channels: u16 = 2;
        let bits: u16 = 16;
        let frames: u32 = sample_rate;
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
    fn persisted_queue_atomic_roundtrip_missing_and_corrupt_files() {
        let tmp = tempfile::tempdir().unwrap();
        let qpath = tmp.path().join("queue.json");

        assert!(PersistedQueue::load(&qpath).unwrap().is_none());

        let q = PersistedQueue {
            schema_version: 1,
            items: vec![
                PersistedQueueItem {
                    track_id: "id-1".into(),
                    path: "a.flac".into(),
                },
                PersistedQueueItem {
                    track_id: "id-2".into(),
                    path: "b.flac".into(),
                },
            ],
            current_index: Some(1),
            position_seconds: 42.5,
            shuffle: true,
        };
        q.save(&qpath).unwrap();
        let loaded = PersistedQueue::load(&qpath).unwrap().unwrap();
        assert_eq!(loaded, q);

        std::fs::write(&qpath, "{corrupt json").unwrap();
        assert!(PersistedQueue::load(&qpath).is_err());
    }

    #[test]
    fn persisted_queue_skips_missing_files_remaps_index_and_restores_engine() {
        let tmp = tempfile::tempdir().unwrap();
        let db = LibraryDb::open_in_memory().unwrap();
        let wav1 = tmp.path().join("one.wav");
        let wav2 = tmp.path().join("two.wav");
        write_wav(&wav1);
        write_wav(&wav2);

        let persisted = PersistedQueue {
            schema_version: 1,
            items: vec![
                PersistedQueueItem {
                    track_id: String::new(),
                    path: tmp.path().join("deleted.wav").to_string_lossy().to_string(),
                },
                PersistedQueueItem {
                    track_id: String::new(),
                    path: wav1.to_string_lossy().to_string(),
                },
                PersistedQueueItem {
                    track_id: String::new(),
                    path: wav2.to_string_lossy().to_string(),
                },
            ],
            current_index: Some(2),
            position_seconds: 0.4,
            shuffle: false,
        };

        let (resolved, idx) = persisted.resolve_tracks(&db);
        assert_eq!(resolved.len(), 2);
        assert_eq!(idx, Some(1));

        let mut engine = PlaybackEngine::new(Arc::new(NullAudioProvider));
        let restored = persisted.restore_into_engine(&db, &mut engine, false).unwrap();
        assert!(restored);
        let st = engine.status();
        assert_eq!(st.queue_count, 2);
        assert_eq!(st.current_index, Some(1));
        assert!((st.position_seconds - 0.4).abs() < 0.15, "pos={}", st.position_seconds);

        let snap = PersistedQueue::from_engine(&mut engine);
        assert_eq!(snap.items.len(), 2);
        assert_eq!(snap.current_index, Some(1));
    }
}
