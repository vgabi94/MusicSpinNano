use std::collections::{HashSet, VecDeque};

use rand::Rng;

use crate::db::TrackRecord;
use crate::{Error, Result};

pub const LOOKAHEAD_COUNT: usize = 6;
pub const FAVORITE_WEIGHT: u32 = 2;

#[derive(Debug, Clone)]
pub struct RadioPicker {
    pool: Vec<TrackRecord>,
    favorites: HashSet<String>,
    prefer_favorites: bool,
    recent_ids: VecDeque<String>,
    lookahead: VecDeque<TrackRecord>,
}

impl RadioPicker {
    pub fn new(
        pool: Vec<TrackRecord>,
        favorites: HashSet<String>,
        prefer_favorites: bool,
    ) -> Result<Self> {
        if pool.is_empty() {
            return Err(Error::NotFound("radio pool has no matching tracks".into()));
        }
        let mut picker = Self {
            pool,
            favorites,
            prefer_favorites,
            recent_ids: VecDeque::new(),
            lookahead: VecDeque::new(),
        };
        picker.refill_lookahead();
        Ok(picker)
    }

    pub fn pool_len(&self) -> usize {
        self.pool.len()
    }

    pub fn lookahead(&self) -> Vec<TrackRecord> {
        self.lookahead.iter().cloned().collect()
    }

    pub fn next_track(&mut self) -> TrackRecord {
        self.refill_lookahead();
        let next = self
            .lookahead
            .pop_front()
            .unwrap_or_else(|| self.pool[0].clone());
        self.refill_lookahead();
        next
    }

    fn refill_lookahead(&mut self) {
        let target = LOOKAHEAD_COUNT.min(self.pool.len().max(1));
        while self.lookahead.len() < target {
            let pick = self.pick_one();
            self.record_recent(&pick.id);
            self.lookahead.push_back(pick);
        }
    }

    fn pick_one(&self) -> TrackRecord {
        if self.pool.len() == 1 {
            return self.pool[0].clone();
        }

        let candidates: Vec<&TrackRecord> = self
            .pool
            .iter()
            .filter(|t| !self.recent_ids.contains(&t.id))
            .collect();
        let active: Vec<&TrackRecord> = if candidates.is_empty() {
            self.pool.iter().collect()
        } else {
            candidates
        };

        let total_weight: u32 = active.iter().map(|t| self.weight(t)).sum();
        let mut rng = rand::rng();
        let mut target = rng.random_range(0..total_weight);
        for track in &active {
            let w = self.weight(track);
            if target < w {
                return (*track).clone();
            }
            target -= w;
        }
        active[0].clone()
    }

    fn weight(&self, track: &TrackRecord) -> u32 {
        if self.prefer_favorites && self.favorites.contains(&track.id) {
            FAVORITE_WEIGHT
        } else {
            1
        }
    }

    fn record_recent(&mut self, id: &str) {
        let max_recent = (self.pool.len() / 2).clamp(1, 24);
        self.recent_ids.push_back(id.to_string());
        while self.recent_ids.len() > max_recent {
            self.recent_ids.pop_front();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::album_key;

    fn dummy_track(id: &str) -> TrackRecord {
        TrackRecord {
            id: id.into(),
            path: format!("/music/{id}.flac"),
            path_key: format!("/music/{id}.flac"),
            folder_id: "f1".into(),
            title: id.into(),
            artist: "Artist".into(),
            album_artist: "Artist".into(),
            album: "Album".into(),
            album_id: album_key("Artist", "Album"),
            track_number: None,
            disc_number: None,
            year: Some(1965),
            genre: Some("Jazz".into()),
            duration_seconds: 200.0,
            format: "flac".into(),
            sample_rate: 44_100,
            bits_per_sample: Some(16),
            bitrate_kbps: Some(900),
            channels: 2,
            is_lossless: true,
            is_hi_res: false,
            has_embedded_cover: false,
            replaygain_track_gain: None,
            replaygain_track_peak: None,
            replaygain_album_gain: None,
            replaygain_album_peak: None,
            size_bytes: 100,
            modified_utc: 1,
        }
    }

    #[test]
    fn empty_pool_returns_not_found() {
        assert!(matches!(
            RadioPicker::new(vec![], HashSet::new(), false),
            Err(Error::NotFound(_))
        ));
    }

    #[test]
    fn single_track_pool_repeats_cleanly() {
        let mut picker = RadioPicker::new(vec![dummy_track("solo")], HashSet::new(), false).unwrap();
        assert_eq!(picker.lookahead().len(), 1);
        assert_eq!(picker.next_track().id, "solo");
        assert_eq!(picker.next_track().id, "solo");
    }

    #[test]
    fn multi_track_pool_fills_lookahead_and_avoids_immediate_repeats() {
        let pool: Vec<TrackRecord> = (0..12).map(|i| dummy_track(&format!("t{i}"))).collect();
        let mut picker = RadioPicker::new(pool, HashSet::new(), false).unwrap();
        assert_eq!(picker.lookahead().len(), LOOKAHEAD_COUNT);

        let mut prev = picker.next_track().id;
        for _ in 0..20 {
            let cur = picker.next_track().id;
            assert_ne!(cur, prev, "radio picker should not pick same track back-to-back");
            prev = cur;
        }
    }
}
