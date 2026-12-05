use serde::{Deserialize, Serialize};

use crate::radio::RadioFilter;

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
