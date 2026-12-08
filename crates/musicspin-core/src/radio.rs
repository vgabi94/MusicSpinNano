use std::path::Path;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::{Error, Result};

pub const RECENT_STATION_LIMIT: usize = 6;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "PascalCase")]
pub struct YearRange {
    pub from: i32,
    pub to: i32,
}

impl YearRange {
    pub fn parse(text: &str) -> Result<Self> {
        let trimmed = text.trim();
        let (a, b) = match trimmed.split_once('-') {
            Some((from, to)) => (from.trim(), to.trim()),
            None => (trimmed, trimmed),
        };
        let from: i32 = a
            .parse()
            .map_err(|_| Error::InvalidArgument(format!("invalid year range '{text}'")))?;
        let to: i32 = b
            .parse()
            .map_err(|_| Error::InvalidArgument(format!("invalid year range '{text}'")))?;
        if !(0..=9999).contains(&from) || !(0..=9999).contains(&to) || from > to {
            return Err(Error::InvalidArgument(format!(
                "invalid year range '{text}'"
            )));
        }
        Ok(Self { from, to })
    }

    pub fn contains(&self, year: Option<i32>) -> bool {
        matches!(year, Some(y) if y >= self.from && y <= self.to)
    }

    pub fn label(&self) -> String {
        if self.from == self.to {
            self.from.to_string()
        } else if self.from % 10 == 0 && self.to == self.from + 9 {
            format!("{}s", self.from)
        } else {
            format!("{}-{}", self.from, self.to)
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "PascalCase", default)]
pub struct RadioFilter {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artists: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub albums: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub genres: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub years: Option<Vec<YearRange>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub formats: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub searches: Option<Vec<String>>,
    pub hi_res: bool,
    pub favorites: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub prefer_favorites: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exclude_artists: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exclude_albums: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exclude_genres: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exclude_years: Option<Vec<YearRange>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exclude_formats: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exclude_searches: Option<Vec<String>>,
}

fn is_false(v: &bool) -> bool {
    !*v
}

impl RadioFilter {
    pub fn is_empty(&self) -> bool {
        self.artists.as_deref().unwrap_or_default().is_empty()
            && self.albums.as_deref().unwrap_or_default().is_empty()
            && self.genres.as_deref().unwrap_or_default().is_empty()
            && self.years.as_deref().unwrap_or_default().is_empty()
            && self.formats.as_deref().unwrap_or_default().is_empty()
            && self.searches.as_deref().unwrap_or_default().is_empty()
            && !self.hi_res
            && !self.favorites
    }

    pub fn describe(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if let Some(genres) = &self.genres {
            if !genres.is_empty() {
                parts.push(genres.join(" or "));
            }
        }
        if let Some(years) = &self.years {
            if !years.is_empty() {
                let labels: Vec<String> = years.iter().map(YearRange::label).collect();
                parts.push(labels.join(" or "));
            }
        }
        if let Some(formats) = &self.formats {
            if !formats.is_empty() {
                let upper: Vec<String> = formats.iter().map(|f| f.to_uppercase()).collect();
                parts.push(upper.join(" or "));
            }
        }
        if self.hi_res {
            parts.push("Hi-Res".to_string());
        }
        if self.favorites {
            parts.push("Favorites".to_string());
        }
        if let Some(artists) = &self.artists {
            if !artists.is_empty() {
                parts.push(artists.join(" or "));
            }
        }
        if let Some(albums) = &self.albums {
            if !albums.is_empty() {
                parts.push(albums.join(" or "));
            }
        }
        if let Some(searches) = &self.searches {
            if !searches.is_empty() {
                parts.push(searches.join(" or "));
            }
        }

        let mut excludes: Vec<String> = Vec::new();
        for list in [
            &self.exclude_genres,
            &self.exclude_formats,
            &self.exclude_artists,
            &self.exclude_albums,
            &self.exclude_searches,
        ]
        .into_iter()
        .flatten()
        {
            excludes.extend(list.iter().cloned());
        }
        if let Some(ex_years) = &self.exclude_years {
            excludes.extend(ex_years.iter().map(YearRange::label));
        }
        if !excludes.is_empty() {
            parts.push(format!("not {}", excludes.join(", ")));
        }

        if parts.is_empty() {
            "Whole library".to_string()
        } else {
            parts.join(" · ")
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct RecentStation {
    pub filter: RadioFilter,
    pub started_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct SavedStation {
    pub name: String,
    pub filter: RadioFilter,
    pub saved_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct StationsFile {
    pub version: u32,
    pub recent: Vec<RecentStation>,
    pub saved: Vec<SavedStation>,
}

impl Default for StationsFile {
    fn default() -> Self {
        Self {
            version: 1,
            recent: Vec::new(),
            saved: Vec::new(),
        }
    }
}

impl StationsFile {
    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = std::fs::read_to_string(path)?;
        Ok(serde_json::from_str(&raw)?)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
        let body = serde_json::to_string_pretty(self)?;
        std::fs::write(&tmp, body)?;
        if path.exists() {
            let _ = std::fs::remove_file(path);
        }
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    pub fn save_station(&mut self, name: String, filter: RadioFilter, replace: bool) -> Result<()> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(Error::InvalidArgument("station name must not be empty".into()));
        }
        if let Some(existing) = self
            .saved
            .iter_mut()
            .find(|s| s.name.eq_ignore_ascii_case(trimmed))
        {
            if !replace {
                return Err(Error::InvalidArgument(format!(
                    "station '{trimmed}' already exists"
                )));
            }
            existing.name = trimmed.to_string();
            existing.filter = filter;
            existing.saved_at = Utc::now();
        } else {
            self.saved.push(SavedStation {
                name: trimmed.to_string(),
                filter,
                saved_at: Utc::now(),
            });
        }
        self.saved
            .sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        Ok(())
    }

    pub fn delete_station(&mut self, name: &str) -> bool {
        let trimmed = name.trim();
        let before = self.saved.len();
        self.saved.retain(|s| !s.name.eq_ignore_ascii_case(trimmed));
        self.saved.len() != before
    }

    pub fn record_recent(&mut self, filter: RadioFilter) {
        self.recent.retain(|r| r.filter != filter);
        self.recent.insert(
            0,
            RecentStation {
                filter,
                started_at: Utc::now(),
            },
        );
        self.recent.truncate(RECENT_STATION_LIMIT);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn year_range_parse_happy_and_unhappy() {
        assert_eq!(YearRange::parse("1959").unwrap(), YearRange { from: 1959, to: 1959 });
        let sixties = YearRange::parse("1960-1969").unwrap();
        assert_eq!(sixties.label(), "1960s");
        assert!(sixties.contains(Some(1965)));
        assert!(!sixties.contains(Some(1970)));
        assert!(!sixties.contains(None));

        assert!(YearRange::parse("1970-1960").is_err());
        assert!(YearRange::parse("abc").is_err());
        assert!(YearRange::parse("10000").is_err());
        assert!(YearRange::parse("").is_err());
    }

    #[test]
    fn station_save_replace_and_recent_cap() {
        let mut file = StationsFile::default();
        let filter = RadioFilter {
            genres: Some(vec!["Jazz".into()]),
            ..Default::default()
        };

        assert!(file.save_station("   ".into(), filter.clone(), false).is_err());
        file.save_station("Jazz Night".into(), filter.clone(), false).unwrap();
        assert!(file.save_station("jazz night".into(), filter.clone(), false).is_err());
        file.save_station("Jazz Night".into(), filter.clone(), true).unwrap();
        assert_eq!(file.saved.len(), 1);

        for i in 0..10 {
            file.record_recent(RadioFilter {
                genres: Some(vec![format!("Genre{i}")]),
                ..Default::default()
            });
        }
        assert_eq!(file.recent.len(), RECENT_STATION_LIMIT);
        assert_eq!(file.recent[0].filter.describe(), "Genre9");
    }
}
