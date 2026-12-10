use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{Error, Result};

pub const SKIN_STAGE_WIDTH: f32 = 264.0;
pub const SKIN_STAGE_HEIGHT: f32 = 170.0;
pub const SKIN_SCHEMA_VERSION: u32 = 1;
pub const MAX_SVG_BYTES: u64 = 2 * 1024 * 1024;
pub const JEWEL_CASE_SKIN_ID: &str = "jewel-case";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SkinStage {
    #[serde(default = "default_stage_width")]
    pub width: f32,
    #[serde(default = "default_stage_height")]
    pub height: f32,
}

fn default_stage_width() -> f32 {
    SKIN_STAGE_WIDTH
}

fn default_stage_height() -> f32 {
    SKIN_STAGE_HEIGHT
}

impl Default for SkinStage {
    fn default() -> Self {
        Self {
            width: SKIN_STAGE_WIDTH,
            height: SKIN_STAGE_HEIGHT,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SkinDiscSpec {
    #[serde(default = "default_center_x")]
    pub center_x: f32,
    #[serde(default = "default_center_y")]
    pub center_y: f32,
    #[serde(default = "default_diameter")]
    pub diameter: f32,
    #[serde(default)]
    pub rotate_sheen: bool,
}

fn default_center_x() -> f32 {
    SKIN_STAGE_WIDTH / 2.0
}

fn default_center_y() -> f32 {
    SKIN_STAGE_HEIGHT / 2.0
}

fn default_diameter() -> f32 {
    122.0
}

impl Default for SkinDiscSpec {
    fn default() -> Self {
        Self {
            center_x: default_center_x(),
            center_y: default_center_y(),
            diameter: default_diameter(),
            rotate_sheen: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SkinLayers {
    pub base: String,
    #[serde(default)]
    pub sheen: Option<String>,
    #[serde(default)]
    pub lid: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SkinManifest {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub theme_hint: Option<String>,
    #[serde(default)]
    pub stage: SkinStage,
    #[serde(default)]
    pub disc: SkinDiscSpec,
    pub layers: SkinLayers,
}

fn default_schema_version() -> u32 {
    SKIN_SCHEMA_VERSION
}

#[derive(Debug, Clone, PartialEq)]
pub struct DiscSkin {
    pub manifest: SkinManifest,
    pub dir: PathBuf,
    pub base_path: PathBuf,
    pub sheen_path: Option<PathBuf>,
    pub lid_path: Option<PathBuf>,
}

impl DiscSkin {
    pub fn id(&self) -> &str {
        &self.manifest.id
    }

    pub fn name(&self) -> &str {
        &self.manifest.name
    }
}

/// Validates that a skin ID is a safe lowercase slug.
pub fn normalize_skin_id(raw: &str) -> String {
    raw.trim()
        .to_ascii_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim_matches('-')
        .to_string()
}

/// Resolves and validates a relative `.svg` layer path inside `skin_dir`.
/// Rejects path traversal (`..`), absolute paths, non-SVG extensions, missing files,
/// oversized files (> 2 MB), and files that do not contain `<svg`.
pub fn resolve_safe_svg_path(skin_dir: &Path, rel: &str) -> Result<PathBuf> {
    let trimmed = rel.trim();
    if trimmed.is_empty() {
        return Err(Error::InvalidArgument("empty SVG layer path".into()));
    }
    let rel_path = Path::new(trimmed);
    if rel_path.is_absolute() {
        return Err(Error::InvalidArgument(format!(
            "skin layer path must be relative: {trimmed}"
        )));
    }
    for comp in rel_path.components() {
        match comp {
            Component::Normal(_) | Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(Error::InvalidArgument(format!(
                    "skin layer path escapes skin directory: {trimmed}"
                )));
            }
        }
    }
    let is_svg = rel_path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("svg"))
        .unwrap_or(false);
    if !is_svg {
        return Err(Error::InvalidArgument(format!(
            "skin layer must be an .svg file: {trimmed}"
        )));
    }
    let full = skin_dir.join(rel_path);
    let meta = std::fs::metadata(&full)?;
    if !meta.is_file() {
        return Err(Error::InvalidArgument(format!(
            "skin layer is not a regular file: {}",
            full.display()
        )));
    }
    if meta.len() == 0 || meta.len() > MAX_SVG_BYTES {
        return Err(Error::InvalidArgument(format!(
            "skin SVG size out of bounds ({} bytes): {}",
            meta.len(),
            full.display()
        )));
    }
    let body = std::fs::read_to_string(&full)?;
    if !body.contains("<svg") || !body.contains("</svg>") {
        return Err(Error::InvalidArgument(format!(
            "skin layer is not valid SVG markup: {}",
            full.display()
        )));
    }
    Ok(full)
}

/// Loads and validates a single skin directory containing `skin.json` and SVG layers.
pub fn load_skin_dir(skin_dir: &Path) -> Result<DiscSkin> {
    let manifest_path = skin_dir.join("skin.json");
    let raw = std::fs::read_to_string(&manifest_path)?;
    let mut manifest: SkinManifest = serde_json::from_str(&raw)?;

    if manifest.schema_version != SKIN_SCHEMA_VERSION {
        return Err(Error::InvalidArgument(format!(
            "unsupported skin schema_version {}",
            manifest.schema_version
        )));
    }
    if manifest.id.trim().is_empty() {
        if let Some(folder_name) = skin_dir.file_name().and_then(|n| n.to_str()) {
            manifest.id = normalize_skin_id(folder_name);
        }
    } else {
        manifest.id = normalize_skin_id(&manifest.id);
    }
    if manifest.id.is_empty()
        || manifest.id == "full"
        || manifest.id == "full-disc"
        || manifest.id == JEWEL_CASE_SKIN_ID
    {
        return Err(Error::InvalidArgument(format!(
            "invalid or reserved skin id '{}'",
            manifest.id
        )));
    }
    manifest.name = manifest.name.trim().to_string();
    if manifest.name.is_empty() {
        return Err(Error::InvalidArgument("skin name cannot be empty".into()));
    }
    if !manifest.stage.width.is_finite()
        || !manifest.stage.height.is_finite()
        || manifest.stage.width < 64.0
        || manifest.stage.height < 64.0
    {
        return Err(Error::InvalidArgument("invalid skin stage dimensions".into()));
    }
    if !manifest.disc.center_x.is_finite()
        || !manifest.disc.center_y.is_finite()
        || !manifest.disc.diameter.is_finite()
        || !(40.0..=220.0).contains(&manifest.disc.diameter)
    {
        return Err(Error::InvalidArgument(
            "skin disc diameter must be between 40 and 220".into(),
        ));
    }

    let base_path = resolve_safe_svg_path(skin_dir, &manifest.layers.base)?;
    let sheen_path = match manifest.layers.sheen.as_deref() {
        Some(s) if !s.trim().is_empty() => Some(resolve_safe_svg_path(skin_dir, s)?),
        _ => None,
    };
    let lid_path = match manifest.layers.lid.as_deref() {
        Some(l) if !l.trim().is_empty() => Some(resolve_safe_svg_path(skin_dir, l)?),
        _ => None,
    };

    Ok(DiscSkin {
        manifest,
        dir: skin_dir.to_path_buf(),
        base_path,
        sheen_path,
        lid_path,
    })
}

/// Discovers all valid skins inside a single `skins/` folder, skipping invalid entries safely.
pub fn discover_skins_in_dir(skins_dir: &Path) -> Vec<DiscSkin> {
    let Ok(entries) = std::fs::read_dir(skins_dir) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() && path.join("skin.json").is_file() {
            if let Ok(skin) = load_skin_dir(&path) {
                found.push(skin);
            }
        }
    }
    found.sort_by(|a, b| {
        a.name()
            .to_ascii_lowercase()
            .cmp(&b.name().to_ascii_lowercase())
            .then_with(|| a.id().cmp(b.id()))
    });
    found
}

/// Discovers skins across multiple directories; later directories override earlier ones by `id`.
pub fn discover_skins_from_dirs(dirs: &[PathBuf]) -> Vec<DiscSkin> {
    let mut by_id: BTreeMap<String, DiscSkin> = BTreeMap::new();
    for dir in dirs {
        for skin in discover_skins_in_dir(dir) {
            by_id.insert(skin.id().to_string(), skin);
        }
    }
    let mut list: Vec<DiscSkin> = by_id.into_values().collect();
    list.sort_by(|a, b| {
        a.name()
            .to_ascii_lowercase()
            .cmp(&b.name().to_ascii_lowercase())
            .then_with(|| a.id().cmp(b.id()))
    });
    list
}

pub fn find_skin_by_id<'a>(skins: &'a [DiscSkin], id: &str) -> Option<&'a DiscSkin> {
    let norm = normalize_skin_id(id);
    if norm.is_empty() {
        return None;
    }
    skins.iter().find(|s| s.id() == norm)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINIMAL_SVG: &str =
        r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 264 170"><rect width="264" height="170"/></svg>"#;

    fn write_skin(root: &Path, folder: &str, json: &str, svgs: &[(&str, &str)]) {
        let dir = root.join(folder);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("skin.json"), json).unwrap();
        for (name, body) in svgs {
            let p = dir.join(name);
            if let Some(parent) = p.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(p, body).unwrap();
        }
    }

    #[test]
    fn discover_skins_loads_valid_svg_skins_and_applies_precedence() {
        let tmp = tempfile::tempdir().unwrap();
        let bundled = tmp.path().join("bundled");
        let portable = tmp.path().join("portable");

        write_skin(
            &bundled,
            "cd-graphite",
            r#"{
                "schema_version": 1,
                "id": "cd-graphite",
                "name": "Graphite Square",
                "disc": { "center_x": 132, "center_y": 85, "diameter": 122 },
                "layers": { "base": "base.svg", "sheen": "sheen.svg", "lid": "lid.svg" }
            }"#,
            &[
                ("base.svg", MINIMAL_SVG),
                ("sheen.svg", MINIMAL_SVG),
                ("lid.svg", MINIMAL_SVG),
            ],
        );
        write_skin(
            &bundled,
            "cd-alu",
            r#"{
                "schema_version": 1,
                "name": "CNC Aluminium",
                "layers": { "base": "base.svg" }
            }"#,
            &[("base.svg", MINIMAL_SVG)],
        );
        // Override cd-graphite in portable dir with custom name & disc diameter
        write_skin(
            &portable,
            "cd-graphite",
            r#"{
                "schema_version": 1,
                "id": "cd-graphite",
                "name": "Graphite Custom",
                "disc": { "center_x": 132, "center_y": 85, "diameter": 130 },
                "layers": { "base": "base.svg" }
            }"#,
            &[("base.svg", MINIMAL_SVG)],
        );

        let skins = discover_skins_from_dirs(&[bundled, portable]);
        assert_eq!(skins.len(), 2);
        // Sorted alphabetically by name: CNC Aluminium, Graphite Custom
        assert_eq!(skins[0].id(), "cd-alu");
        assert_eq!(skins[0].name(), "CNC Aluminium");
        assert!(skins[0].sheen_path.is_none());

        let g = find_skin_by_id(&skins, "CD-GRAPHITE").unwrap();
        assert_eq!(g.name(), "Graphite Custom");
        assert_eq!(g.manifest.disc.diameter, 130.0);
        assert!(g.lid_path.is_none());
    }

    #[test]
    fn loader_rejects_traversal_non_svg_corrupt_and_invalid_bounds() {
        let tmp = tempfile::tempdir().unwrap();
        let skins_root = tmp.path().join("skins");
        std::fs::write(tmp.path().join("escape.svg"), MINIMAL_SVG).unwrap();

        // Path traversal attempt
        write_skin(
            &skins_root,
            "evil-traversal",
            r#"{ "schema_version": 1, "name": "Evil", "layers": { "base": "../../escape.svg" } }"#,
            &[],
        );
        // PNG rejected (SVG-only)
        write_skin(
            &skins_root,
            "png-only",
            r#"{ "schema_version": 1, "name": "Raster", "layers": { "base": "base.png" } }"#,
            &[("base.png", "not-svg")],
        );
        // Corrupt SVG content
        write_skin(
            &skins_root,
            "bad-svg",
            r#"{ "schema_version": 1, "name": "Broken", "layers": { "base": "base.svg" } }"#,
            &[("base.svg", "hello world")],
        );
        // Unsupported schema version
        write_skin(
            &skins_root,
            "future-schema",
            r#"{ "schema_version": 99, "name": "Future", "layers": { "base": "base.svg" } }"#,
            &[("base.svg", MINIMAL_SVG)],
        );
        // Invalid diameter
        write_skin(
            &skins_root,
            "bad-size",
            r#"{ "schema_version": 1, "name": "Huge", "disc": { "diameter": 500 }, "layers": { "base": "base.svg" } }"#,
            &[("base.svg", MINIMAL_SVG)],
        );
        // Reserved built-in visual ID ("jewel-case") rejected
        write_skin(
            &skins_root,
            "jewel-case",
            r#"{ "schema_version": 1, "id": "jewel-case", "name": "Spoof", "layers": { "base": "base.svg" } }"#,
            &[("base.svg", MINIMAL_SVG)],
        );
        // Corrupt JSON
        write_skin(&skins_root, "bad-json", "{not valid json", &[]);

        let skins = discover_skins_in_dir(&skins_root);
        assert!(skins.is_empty(), "all invalid skins must be rejected safely");
    }
}
