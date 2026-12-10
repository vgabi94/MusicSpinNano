use std::collections::{HashMap, HashSet};
use std::path::Path;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::db::{matches_radio_filter, split_track_genres, TrackRecord};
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
        if trimmed.is_empty() {
            return Err(Error::InvalidArgument(format!(
                "invalid year range '{text}'"
            )));
        }

        // Decade shorthand: "1990s", "2000s", "90s", "00s", "20s"
        if let Some(stem) = trimmed.strip_suffix('s').or_else(|| trimmed.strip_suffix('S')) {
            if !stem.is_empty() && stem.chars().all(|c| c.is_ascii_digit()) {
                if stem.len() == 4 {
                    let from: i32 = stem.parse().map_err(|_| {
                        Error::InvalidArgument(format!("invalid decade '{text}'"))
                    })?;
                    if (1000..=9990).contains(&from) && from % 10 == 0 {
                        return Ok(Self {
                            from,
                            to: from + 9,
                        });
                    }
                } else if stem.len() == 2 {
                    let short: i32 = stem.parse().map_err(|_| {
                        Error::InvalidArgument(format!("invalid decade '{text}'"))
                    })?;
                    if short % 10 == 0 {
                        let from = if short <= 29 { 2000 + short } else { 1900 + short };
                        return Ok(Self {
                            from,
                            to: from + 9,
                        });
                    }
                }
            }
            return Err(Error::InvalidArgument(format!(
                "invalid decade '{text}' (use e.g. 1990s or 90s)"
            )));
        }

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

    pub fn apply_token(&mut self, token: &RadioToken) {
        let push_unique = |slot: &mut Option<Vec<String>>, val: &str| {
            let list = slot.get_or_insert_with(Vec::new);
            if !list.iter().any(|existing| existing.eq_ignore_ascii_case(val)) {
                list.push(val.to_string());
            }
        };
        let push_unique_year = |slot: &mut Option<Vec<YearRange>>, yr: YearRange| {
            let list = slot.get_or_insert_with(Vec::new);
            if !list.contains(&yr) {
                list.push(yr);
            }
        };

        match (token.kind, token.excluded) {
            (RadioTokenKind::Genre, false) => push_unique(&mut self.genres, &token.value),
            (RadioTokenKind::Genre, true) => push_unique(&mut self.exclude_genres, &token.value),
            (RadioTokenKind::Artist, false) => push_unique(&mut self.artists, &token.value),
            (RadioTokenKind::Artist, true) => push_unique(&mut self.exclude_artists, &token.value),
            (RadioTokenKind::Album, false) => push_unique(&mut self.albums, &token.value),
            (RadioTokenKind::Album, true) => push_unique(&mut self.exclude_albums, &token.value),
            (RadioTokenKind::Year, false) => {
                if let Ok(yr) = YearRange::parse(&token.value) {
                    push_unique_year(&mut self.years, yr);
                }
            }
            (RadioTokenKind::Year, true) => {
                if let Ok(yr) = YearRange::parse(&token.value) {
                    push_unique_year(&mut self.exclude_years, yr);
                }
            }
            (RadioTokenKind::Format, false) => {
                push_unique(&mut self.formats, &token.value.to_uppercase())
            }
            (RadioTokenKind::Format, true) => {
                push_unique(&mut self.exclude_formats, &token.value.to_uppercase())
            }
            (RadioTokenKind::Search, false) => push_unique(&mut self.searches, &token.value),
            (RadioTokenKind::Search, true) => {
                push_unique(&mut self.exclude_searches, &token.value)
            }
        }
    }

    pub fn to_tokens(&self) -> Vec<RadioToken> {
        let mut out = Vec::new();
        fn push_strs(
            out: &mut Vec<RadioToken>,
            kind: RadioTokenKind,
            list: &Option<Vec<String>>,
            excluded: bool,
        ) {
            if let Some(items) = list {
                for item in items {
                    let trimmed = item.trim();
                    if !trimmed.is_empty() {
                        out.push(RadioToken {
                            kind,
                            value: if kind == RadioTokenKind::Format {
                                trimmed.to_uppercase()
                            } else {
                                trimmed.to_string()
                            },
                            excluded,
                        });
                    }
                }
            }
        }
        fn push_years(out: &mut Vec<RadioToken>, list: &Option<Vec<YearRange>>, excluded: bool) {
            if let Some(items) = list {
                for yr in items {
                    out.push(RadioToken {
                        kind: RadioTokenKind::Year,
                        value: yr.label(),
                        excluded,
                    });
                }
            }
        }

        push_strs(&mut out, RadioTokenKind::Genre, &self.genres, false);
        push_strs(&mut out, RadioTokenKind::Artist, &self.artists, false);
        push_strs(&mut out, RadioTokenKind::Album, &self.albums, false);
        push_years(&mut out, &self.years, false);
        push_strs(&mut out, RadioTokenKind::Format, &self.formats, false);
        push_strs(&mut out, RadioTokenKind::Search, &self.searches, false);

        push_strs(&mut out, RadioTokenKind::Genre, &self.exclude_genres, true);
        push_strs(&mut out, RadioTokenKind::Artist, &self.exclude_artists, true);
        push_strs(&mut out, RadioTokenKind::Album, &self.exclude_albums, true);
        push_years(&mut out, &self.exclude_years, true);
        push_strs(&mut out, RadioTokenKind::Format, &self.exclude_formats, true);
        push_strs(&mut out, RadioTokenKind::Search, &self.exclude_searches, true);

        out
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RadioTokenKind {
    Genre,
    Artist,
    Album,
    Year,
    Format,
    Search,
}

impl RadioTokenKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Genre => "Genre",
            Self::Artist => "Artist",
            Self::Album => "Album",
            Self::Year => "Year",
            Self::Format => "Format",
            Self::Search => "Text",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::Genre => "GEN",
            Self::Artist => "ART",
            Self::Album => "ALB",
            Self::Year => "YR",
            Self::Format => "FMT",
            Self::Search => "TXT",
        }
    }

    pub fn parse_prefix(prefix: &str) -> Option<Self> {
        match prefix.trim().to_ascii_lowercase().as_str() {
            "genre" | "g" => Some(Self::Genre),
            "artist" | "a" => Some(Self::Artist),
            "album" | "al" => Some(Self::Album),
            "year" | "y" | "decade" => Some(Self::Year),
            "format" | "fmt" | "f" => Some(Self::Format),
            "search" | "q" | "text" => Some(Self::Search),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RadioToken {
    pub kind: RadioTokenKind,
    pub value: String,
    pub excluded: bool,
}

impl RadioToken {
    pub fn new(kind: RadioTokenKind, value: impl Into<String>, excluded: bool) -> Self {
        let raw = value.into();
        let trimmed = raw.trim();
        let normalized = match kind {
            RadioTokenKind::Format => trimmed.to_uppercase(),
            RadioTokenKind::Year => YearRange::parse(trimmed)
                .map(|r| r.label())
                .unwrap_or_else(|_| trimmed.to_string()),
            _ => trimmed.to_string(),
        };
        Self {
            kind,
            value: normalized,
            excluded,
        }
    }

    pub fn display_label(&self) -> String {
        if self.excluded {
            format!("−{}", self.value)
        } else {
            self.value.clone()
        }
    }

    pub fn matches_identity(&self, other: &Self) -> bool {
        self.kind == other.kind && self.value.eq_ignore_ascii_case(&other.value)
    }

    pub fn parse_input(raw: &str) -> Result<Option<Self>> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }

        let (excluded, body) = if let Some(rest) = trimmed
            .strip_prefix('-')
            .or_else(|| trimmed.strip_prefix('!'))
        {
            (true, rest.trim())
        } else {
            (false, trimmed)
        };

        if body.is_empty() {
            return Err(Error::InvalidArgument(
                "type a filter after '-' (e.g. -metal or -year:90s)".into(),
            ));
        }

        if let Some((prefix, rest)) = body.split_once(':') {
            let p = prefix.trim();
            if let Some(kind) = RadioTokenKind::parse_prefix(p) {
                let val = rest.trim();
                if val.is_empty() {
                    return Err(Error::InvalidArgument(format!(
                        "enter a value after '{p}:'"
                    )));
                }
                if kind == RadioTokenKind::Year {
                    let yr = YearRange::parse(val)?;
                    return Ok(Some(Self {
                        kind,
                        value: yr.label(),
                        excluded,
                    }));
                }
                return Ok(Some(Self::new(kind, val, excluded)));
            }

            if !p.is_empty() && p.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                return Err(Error::InvalidArgument(format!(
                    "unknown prefix '{p}:' — use genre:, artist:, album:, year:, format:"
                )));
            }
        }

        if let Some(yr) = try_parse_bare_year(body) {
            return Ok(Some(Self {
                kind: RadioTokenKind::Year,
                value: yr.label(),
                excluded,
            }));
        }

        Ok(Some(Self {
            kind: RadioTokenKind::Search,
            value: body.to_string(),
            excluded,
        }))
    }
}

fn try_parse_bare_year(text: &str) -> Option<YearRange> {
    let trimmed = text.trim();
    if trimmed.ends_with('s') || trimmed.ends_with('S') {
        return YearRange::parse(trimmed).ok();
    }
    if let Some((a, b)) = trimmed.split_once('-') {
        let a = a.trim();
        let b = b.trim();
        if a.len() == 4
            && b.len() == 4
            && a.chars().all(|c| c.is_ascii_digit())
            && b.chars().all(|c| c.is_ascii_digit())
        {
            let range = YearRange::parse(trimmed).ok()?;
            if (1000..=2999).contains(&range.from) && (1000..=2999).contains(&range.to) {
                return Some(range);
            }
        }
        return None;
    }
    if trimmed.len() == 4 && trimmed.chars().all(|c| c.is_ascii_digit()) {
        let range = YearRange::parse(trimmed).ok()?;
        if (1000..=2999).contains(&range.from) {
            return Some(range);
        }
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RadioBuildPreview {
    pub filter: RadioFilter,
    pub draft_error: Option<String>,
    pub draft_token: Option<RadioToken>,
}

pub fn build_radio_preview(
    tokens: &[RadioToken],
    draft: &str,
    hi_res: bool,
    favorites: bool,
    prefer_favorites: bool,
) -> RadioBuildPreview {
    let mut filter = RadioFilter {
        hi_res,
        favorites,
        prefer_favorites,
        ..Default::default()
    };
    for tok in tokens {
        filter.apply_token(tok);
    }

    match RadioToken::parse_input(draft) {
        Ok(Some(tok)) => {
            filter.apply_token(&tok);
            RadioBuildPreview {
                filter,
                draft_error: None,
                draft_token: Some(tok),
            }
        }
        Ok(None) => RadioBuildPreview {
            filter,
            draft_error: None,
            draft_token: None,
        },
        Err(Error::InvalidArgument(msg)) => RadioBuildPreview {
            filter,
            draft_error: Some(msg),
            draft_token: None,
        },
        Err(other) => RadioBuildPreview {
            filter,
            draft_error: Some(other.to_string()),
            draft_token: None,
        },
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RadioSuggestion {
    pub kind: RadioTokenKind,
    pub value: String,
    pub track_count: usize,
    pub excluded: bool,
}

impl RadioSuggestion {
    pub fn to_token(&self, excluded_override: Option<bool>) -> RadioToken {
        RadioToken::new(
            self.kind,
            self.value.clone(),
            excluded_override.unwrap_or(self.excluded),
        )
    }
}

pub fn count_radio_matches(
    tracks: &[TrackRecord],
    filter: &RadioFilter,
    favorites: &HashSet<String>,
) -> usize {
    tracks
        .iter()
        .filter(|t| matches_radio_filter(t, filter, favorites))
        .count()
}

pub fn suggest_radio_filters(
    tracks: &[TrackRecord],
    category: Option<RadioTokenKind>,
    raw_query: &str,
    existing: &[RadioToken],
    limit: usize,
) -> Vec<RadioSuggestion> {
    if limit == 0 || tracks.is_empty() {
        return Vec::new();
    }

    let trimmed = raw_query.trim();
    let (excluded, body) = if let Some(rest) = trimmed
        .strip_prefix('-')
        .or_else(|| trimmed.strip_prefix('!'))
    {
        (true, rest.trim())
    } else {
        (false, trimmed)
    };

    let (effective_category, needle, has_explicit_prefix) =
        if let Some((prefix, rest)) = body.split_once(':') {
            if let Some(kind) = RadioTokenKind::parse_prefix(prefix) {
                if kind == RadioTokenKind::Search {
                    return Vec::new();
                }
                (Some(kind), rest.trim(), true)
            } else {
                // Unknown prefix — don't offer misleading suggestions while an error is shown
                let p = prefix.trim();
                if !p.is_empty() && p.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                    return Vec::new();
                }
                (category, body, false)
            }
        } else {
            (category, body, false)
        };

    // Only show suggestions when a facet category is open, a known prefix was typed,
    // or the user typed at least 1 character (or `-` to browse exclusions).
    if effective_category.is_none() && needle.is_empty() && !has_explicit_prefix && !excluded {
        return Vec::new();
    }

    let mut counts: HashMap<(RadioTokenKind, String), (String, usize)> = HashMap::new();
    let mut bump = |kind: RadioTokenKind, display: &str| {
        let trimmed = display.trim();
        if trimmed.is_empty() {
            return;
        }
        let key = (kind, trimmed.to_lowercase());
        counts
            .entry(key)
            .and_modify(|(_, c)| *c += 1)
            .or_insert_with(|| (trimmed.to_string(), 1));
    };

    let want = |k: RadioTokenKind| effective_category.is_none() || effective_category == Some(k);

    for track in tracks {
        if want(RadioTokenKind::Genre) {
            if let Some(raw_genre) = track.genre.as_deref() {
                let mut seen_track_genres = HashSet::new();
                for g in split_track_genres(raw_genre) {
                    if seen_track_genres.insert(g.to_lowercase()) {
                        bump(RadioTokenKind::Genre, g);
                    }
                }
            }
        }
        if want(RadioTokenKind::Artist) {
            let artist = if !track.artist.trim().is_empty() {
                track.artist.as_str()
            } else {
                track.album_artist.as_str()
            };
            bump(RadioTokenKind::Artist, artist);
        }
        if want(RadioTokenKind::Album) {
            bump(RadioTokenKind::Album, &track.album);
        }
        if want(RadioTokenKind::Year) {
            if let Some(y) = track.year {
                if (1000..=2999).contains(&y) {
                    let decade = (y / 10) * 10;
                    let label = format!("{decade}s");
                    bump(RadioTokenKind::Year, &label);
                }
            }
        }
        if want(RadioTokenKind::Format) {
            let fmt = track.format.trim().to_uppercase();
            bump(RadioTokenKind::Format, &fmt);
        }
    }

    let needle_lower = needle.to_lowercase();
    let needle_decade_norm = if needle_lower.ends_with('s') {
        YearRange::parse(&needle_lower).ok().map(|r| r.label().to_lowercase())
    } else {
        None
    };

    let mut ranked: Vec<(u8, usize, RadioSuggestion)> = counts
        .into_iter()
        .filter_map(|((kind, key_lower), (display, track_count))| {
            let candidate_tok = RadioToken::new(kind, &display, excluded);
            if existing.iter().any(|t| t.matches_identity(&candidate_tok)) {
                return None;
            }

            let rank = if needle_lower.is_empty() {
                0u8
            } else if key_lower == needle_lower
                || needle_decade_norm.as_deref() == Some(key_lower.as_str())
            {
                0u8
            } else if key_lower.starts_with(&needle_lower) {
                1u8
            } else if key_lower.contains(&needle_lower) {
                2u8
            } else {
                return None;
            };

            Some((
                rank,
                track_count,
                RadioSuggestion {
                    kind,
                    value: display,
                    track_count,
                    excluded,
                },
            ))
        })
        .collect();

    ranked.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| a.2.value.to_lowercase().cmp(&b.2.value.to_lowercase()))
    });

    ranked.into_iter().take(limit).map(|(_, _, s)| s).collect()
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

    fn sample_track(
        id: &str,
        title: &str,
        artist: &str,
        album: &str,
        genre: Option<&str>,
        year: Option<i32>,
        format: &str,
        is_hi_res: bool,
    ) -> TrackRecord {
        let path = format!("/music/{id}.{format}");
        TrackRecord {
            id: id.into(),
            path_key: path.to_lowercase(),
            path,
            folder_id: "f1".into(),
            title: title.into(),
            artist: artist.into(),
            album_artist: artist.into(),
            album: album.into(),
            album_id: format!("alb-{album}"),
            track_number: Some(1),
            disc_number: Some(1),
            year,
            genre: genre.map(str::to_string),
            duration_seconds: 180.0,
            format: format.into(),
            sample_rate: if is_hi_res { 96_000 } else { 44_100 },
            bits_per_sample: if is_hi_res { Some(24) } else { Some(16) },
            bitrate_kbps: Some(900),
            channels: 2,
            is_lossless: format == "FLAC" || format == "WAV",
            is_hi_res,
            has_embedded_cover: false,
            replaygain_track_gain: None,
            replaygain_track_peak: None,
            replaygain_album_gain: None,
            replaygain_album_peak: None,
            size_bytes: 1_000_000,
            modified_utc: 0,
        }
    }

    #[test]
    fn year_range_parse_decades() {
        assert_eq!(
            YearRange::parse("1990s").unwrap(),
            YearRange { from: 1990, to: 1999 }
        );
        assert_eq!(
            YearRange::parse("90s").unwrap(),
            YearRange { from: 1990, to: 1999 }
        );
        assert_eq!(
            YearRange::parse("80S").unwrap(),
            YearRange { from: 1980, to: 1989 }
        );
        assert_eq!(
            YearRange::parse("00s").unwrap(),
            YearRange { from: 2000, to: 2009 }
        );
        assert_eq!(
            YearRange::parse("20s").unwrap(),
            YearRange { from: 2020, to: 2029 }
        );
        assert!(YearRange::parse("1995s").is_err());
        assert!(YearRange::parse("95s").is_err());
        assert!(YearRange::parse("s").is_err());
    }

    #[test]
    fn radio_token_parse_prefixes_exclusions_and_errors() {
        assert_eq!(RadioToken::parse_input("   ").unwrap(), None);

        let g = RadioToken::parse_input("genre:Jazz").unwrap().unwrap();
        assert_eq!(g, RadioToken::new(RadioTokenKind::Genre, "Jazz", false));
        assert_eq!(g.display_label(), "Jazz");

        let ex_g = RadioToken::parse_input("-g:Metal").unwrap().unwrap();
        assert_eq!(ex_g, RadioToken::new(RadioTokenKind::Genre, "Metal", true));
        assert_eq!(ex_g.display_label(), "−Metal");

        let a = RadioToken::parse_input("artist: Miles Davis ").unwrap().unwrap();
        assert_eq!(a, RadioToken::new(RadioTokenKind::Artist, "Miles Davis", false));

        let alb = RadioToken::parse_input("al:Kind of Blue").unwrap().unwrap();
        assert_eq!(alb, RadioToken::new(RadioTokenKind::Album, "Kind of Blue", false));

        let fmt = RadioToken::parse_input("fmt:flac").unwrap().unwrap();
        assert_eq!(fmt, RadioToken::new(RadioTokenKind::Format, "FLAC", false));

        let yr_bare = RadioToken::parse_input("90s").unwrap().unwrap();
        assert_eq!(yr_bare, RadioToken::new(RadioTokenKind::Year, "1990s", false));

        let yr_range = RadioToken::parse_input("-1980-1985").unwrap().unwrap();
        assert_eq!(yr_range, RadioToken::new(RadioTokenKind::Year, "1980-1985", true));

        let yr_prefixed = RadioToken::parse_input("year:1975").unwrap().unwrap();
        assert_eq!(yr_prefixed, RadioToken::new(RadioTokenKind::Year, "1975", false));

        // Short bare numbers like album title "21" stay Search, not Year 21 AD
        let short_num = RadioToken::parse_input("21").unwrap().unwrap();
        assert_eq!(short_num.kind, RadioTokenKind::Search);
        assert_eq!(short_num.value, "21");

        // Titles with colons containing spaces stay Search
        let colon_title = RadioToken::parse_input("Part 1: Prelude").unwrap().unwrap();
        assert_eq!(colon_title.kind, RadioTokenKind::Search);

        // Explicit errors for invalid input
        assert!(RadioToken::parse_input("-").is_err());
        assert!(RadioToken::parse_input("genre:").is_err());
        assert!(RadioToken::parse_input("year:199x").is_err());
        assert!(RadioToken::parse_input("bpm:120").is_err());
    }

    #[test]
    fn radio_preview_and_filter_token_roundtrip() {
        let tokens = vec![
            RadioToken::new(RadioTokenKind::Genre, "Jazz", false),
            RadioToken::new(RadioTokenKind::Genre, "Metal", true),
            RadioToken::new(RadioTokenKind::Year, "1990s", false),
            RadioToken::new(RadioTokenKind::Format, "flac", false),
        ];

        let preview = build_radio_preview(&tokens, "artist:Miles Davis", true, false, true);
        assert!(preview.draft_error.is_none());
        assert_eq!(
            preview.draft_token,
            Some(RadioToken::new(RadioTokenKind::Artist, "Miles Davis", false))
        );
        assert!(preview.filter.hi_res);
        assert!(!preview.filter.favorites);
        assert!(preview.filter.prefer_favorites);
        assert_eq!(preview.filter.genres, Some(vec!["Jazz".into()]));
        assert_eq!(preview.filter.exclude_genres, Some(vec!["Metal".into()]));
        assert_eq!(preview.filter.artists, Some(vec!["Miles Davis".into()]));
        assert_eq!(preview.filter.formats, Some(vec!["FLAC".into()]));

        // Roundtrip filter -> tokens -> filter
        let roundtrip_tokens = preview.filter.to_tokens();
        let rebuilt = build_radio_preview(
            &roundtrip_tokens,
            "",
            preview.filter.hi_res,
            preview.filter.favorites,
            preview.filter.prefer_favorites,
        );
        assert_eq!(rebuilt.filter, preview.filter);

        // Invalid draft sets draft_error without dropping committed tokens
        let bad = build_radio_preview(&tokens, "bpm:120", false, false, false);
        assert!(bad.draft_error.is_some());
        assert!(bad.draft_token.is_none());
        assert_eq!(bad.filter.genres, Some(vec!["Jazz".into()]));
    }

    #[test]
    fn suggest_radio_filters_and_count_matches() {
        let tracks = vec![
            sample_track("1", "So What", "Miles Davis", "Kind of Blue", Some("Jazz; Modal"), Some(1959), "FLAC", true),
            sample_track("2", "Freddie Freeloader", "Miles Davis", "Kind of Blue", Some("Jazz"), Some(1959), "FLAC", true),
            sample_track("3", "Time", "Pink Floyd", "Dark Side", Some("Progressive Rock / Rock"), Some(1973), "FLAC", false),
            sample_track("4", "Enter Sandman", "Metallica", "Metallica", Some("Metal"), Some(1991), "MP3", false),
            sample_track("5", "Smells Like Teen Spirit", "Nirvana", "Nevermind", Some("Grunge, Rock"), Some(1991), "FLAC", false),
        ];
        let mut favs = HashSet::new();
        favs.insert("1".to_string());
        favs.insert("5".to_string());

        // Empty query without category returns no suggestions
        assert!(suggest_radio_filters(&tracks, None, "", &[], 8).is_empty());

        // Genre facet picker lists real genres sorted by track count desc
        let genres = suggest_radio_filters(&tracks, Some(RadioTokenKind::Genre), "", &[], 8);
        assert!(genres.iter().all(|s| s.kind == RadioTokenKind::Genre));
        assert_eq!(genres[0].track_count, 2); // Jazz or Rock (both have 2)
        assert!(genres.iter().any(|s| s.value == "Jazz" && s.track_count == 2));
        assert!(genres.iter().any(|s| s.value == "Rock" && s.track_count == 2));
        assert!(genres.iter().any(|s| s.value == "Metal" && s.track_count == 1));

        // Typing "ja" narrows across facets and ranks Jazz first
        let ja = suggest_radio_filters(&tracks, None, "ja", &[], 8);
        assert_eq!(ja[0].kind, RadioTokenKind::Genre);
        assert_eq!(ja[0].value, "Jazz");
        assert_eq!(ja[0].track_count, 2);
        assert!(!ja[0].excluded);

        // Typing "-met" propagates exclusion and matches Metal + Metallica
        let neg = suggest_radio_filters(&tracks, None, "-met", &[], 8);
        assert!(!neg.is_empty());
        assert!(neg.iter().all(|s| s.excluded));
        assert!(neg.iter().any(|s| s.kind == RadioTokenKind::Genre && s.value == "Metal"));
        assert!(neg.iter().any(|s| s.kind == RadioTokenKind::Artist && s.value == "Metallica"));

        // Existing token is excluded from suggestions
        let existing = vec![RadioToken::new(RadioTokenKind::Genre, "Jazz", false)];
        let genres_after = suggest_radio_filters(&tracks, Some(RadioTokenKind::Genre), "", &existing, 8);
        assert!(!genres_after.iter().any(|s| s.value.eq_ignore_ascii_case("Jazz")));

        // Prefix "format:" lists library formats immediately
        let fmts = suggest_radio_filters(&tracks, None, "format:", &[], 8);
        assert_eq!(fmts.len(), 2);
        assert_eq!(fmts[0].value, "FLAC");
        assert_eq!(fmts[0].track_count, 4);
        assert_eq!(fmts[1].value, "MP3");
        assert_eq!(fmts[1].track_count, 1);

        // Decade facet & "90s" query match 1990s (2 tracks)
        let nineties = suggest_radio_filters(&tracks, None, "90s", &[], 8);
        assert_eq!(nineties.len(), 1);
        assert_eq!(nineties[0].kind, RadioTokenKind::Year);
        assert_eq!(nineties[0].value, "1990s");
        assert_eq!(nineties[0].track_count, 2);

        // Live match counts
        let preview_jazz_hires = build_radio_preview(
            &[RadioToken::new(RadioTokenKind::Genre, "Jazz", false)],
            "",
            true,
            false,
            false,
        );
        assert_eq!(count_radio_matches(&tracks, &preview_jazz_hires.filter, &favs), 2);

        let preview_90s_not_metal = build_radio_preview(
            &[
                RadioToken::new(RadioTokenKind::Year, "1990s", false),
                RadioToken::new(RadioTokenKind::Genre, "Metal", true),
            ],
            "",
            false,
            false,
            false,
        );
        assert_eq!(count_radio_matches(&tracks, &preview_90s_not_metal.filter, &favs), 1);

        let preview_favs = build_radio_preview(&[], "", false, true, false);
        assert_eq!(count_radio_matches(&tracks, &preview_favs.filter, &favs), 2);
    }
}
