use std::collections::HashMap;

use serde::{Deserialize, Serialize};

pub const PROMINENT_SHARE: f64 = 0.03;
pub const MIN_CONTRAST: f64 = 4.5;
pub const GREY_CHROMA: u8 = 24;

pub const DEFAULT_ACCENT: Rgb = Rgb::new(0xE8, 0x6A, 0x3C);

const DARK_SURFACES: [Rgb; 2] = [Rgb::new(0x0F, 0x11, 0x16), Rgb::new(0x1B, 0x1F, 0x28)];
const LIGHT_SURFACES: [Rgb; 2] = [Rgb::new(0xF4, 0xF2, 0xEE), Rgb::new(0xDF, 0xDB, 0xD3)];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Rgb {
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    pub fn saturation(self) -> u8 {
        self.r.max(self.g).max(self.b) - self.r.min(self.g).min(self.b)
    }

    pub fn is_grey(self) -> bool {
        self.saturation() < GREY_CHROMA
    }

    pub fn to_hex(self) -> String {
        format!("#{:02X}{:02X}{:02X}", self.r, self.g, self.b)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccentPalette {
    pub base: Rgb,
    pub dark: Rgb,
    pub light: Rgb,
}

impl Default for AccentPalette {
    fn default() -> Self {
        palette_from_base(DEFAULT_ACCENT)
    }
}

pub fn pick_from_rgba(rgba: &[u8]) -> AccentPalette {
    let base = base_color(rgba)
        .filter(|c| !c.is_grey())
        .unwrap_or(DEFAULT_ACCENT);
    palette_from_base(base)
}

pub fn palette_from_base(base: Rgb) -> AccentPalette {
    let raw_dark = mix(base, Rgb::new(255, 255, 255), 0.80);
    let dark = readable(raw_dark, &DARK_SURFACES, true);

    let raw_light = mix(raw_dark, Rgb::new(0, 0, 0), 0.55);
    let light = readable(raw_light, &LIGHT_SURFACES, false);

    AccentPalette { base, dark, light }
}

pub fn base_color(rgba: &[u8]) -> Option<Rgb> {
    let mut buckets: HashMap<u16, (u64, u64, u64, u64)> = HashMap::new();
    let mut total: u64 = 0;

    for px in rgba.chunks_exact(4) {
        if px[3] < 128 {
            continue;
        }
        let r = px[0];
        let g = px[1];
        let b = px[2];
        let key = (((r as u16) >> 4) << 8) | (((g as u16) >> 4) << 4) | ((b as u16) >> 4);
        let entry = buckets.entry(key).or_insert((0, 0, 0, 0));
        entry.0 += r as u64;
        entry.1 += g as u64;
        entry.2 += b as u64;
        entry.3 += 1;
        total += 1;
    }

    if total == 0 {
        return None;
    }

    let mut averages: Vec<(Rgb, u64)> = buckets
        .into_values()
        .map(|(r, g, b, c)| (Rgb::new((r / c) as u8, (g / c) as u8, (b / c) as u8), c))
        .collect();
    averages.sort_by(|a, b| b.1.cmp(&a.1));

    let threshold = (total as f64) * PROMINENT_SHARE;
    let prominent: Vec<(Rgb, u64)> = averages
        .iter()
        .copied()
        .filter(|&(_, c)| (c as f64) >= threshold)
        .collect();

    let pool: &[(Rgb, u64)] = if !prominent.is_empty() {
        &prominent
    } else {
        &averages[..averages.len().min(8)]
    };

    pool.iter()
        .copied()
        .max_by(|a, b| a.0.saturation().cmp(&b.0.saturation()).then(a.1.cmp(&b.1)))
        .map(|(c, _)| c)
}

pub fn mix(a: Rgb, b: Rgb, share: f64) -> Rgb {
    let ch = |x: u8, y: u8| -> u8 {
        ((x as f64 * share) + (y as f64 * (1.0 - share)))
            .round()
            .clamp(0.0, 255.0) as u8
    };
    Rgb::new(ch(a.r, b.r), ch(a.g, b.g), ch(a.b, b.b))
}

pub fn reads_on(ink: Rgb, surfaces: &[Rgb]) -> bool {
    surfaces.iter().all(|&s| contrast(ink, s) >= MIN_CONTRAST)
}

pub fn readable(color: Rgb, surfaces: &[Rgb], lighten: bool) -> Rgb {
    if reads_on(color, surfaces) {
        return color;
    }
    let (h, s, l) = to_hsl(color);
    let end = if lighten { 1.0 } else { 0.0 };
    let extreme = from_hsl(h, s, end);
    if !reads_on(extreme, surfaces) {
        return extreme;
    }
    let mut from = l;
    let mut to = end;
    for _ in 0..20 {
        let mid = (from + to) * 0.5;
        if reads_on(from_hsl(h, s, mid), surfaces) {
            to = mid;
        } else {
            from = mid;
        }
    }
    from_hsl(h, s, to)
}

pub fn contrast(a: Rgb, b: Rgb) -> f64 {
    let la = luminance(a);
    let lb = luminance(b);
    (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
}

pub fn luminance(c: Rgb) -> f64 {
    fn linear(v: u8) -> f64 {
        let x = v as f64 / 255.0;
        if x <= 0.04045 {
            x / 12.92
        } else {
            ((x + 0.055) / 1.055).powf(2.4)
        }
    }
    0.2126 * linear(c.r) + 0.7152 * linear(c.g) + 0.0722 * linear(c.b)
}

fn to_hsl(c: Rgb) -> (f64, f64, f64) {
    let r = c.r as f64 / 255.0;
    let g = c.g as f64 / 255.0;
    let b = c.b as f64 / 255.0;
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let l = (max + min) * 0.5;
    let d = max - min;
    if d == 0.0 {
        return (0.0, 0.0, l);
    }
    let s = d / (1.0 - (2.0 * l - 1.0).abs());
    let h = if (max - r).abs() < f64::EPSILON {
        ((g - b) / d) + if g < b { 6.0 } else { 0.0 }
    } else if (max - g).abs() < f64::EPSILON {
        ((b - r) / d) + 2.0
    } else {
        ((r - g) / d) + 4.0
    };
    (h * 60.0, s, l)
}

fn from_hsl(h: f64, s: f64, l: f64) -> Rgb {
    let chroma = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let x = chroma * (1.0 - (((h / 60.0) % 2.0) - 1.0).abs());
    let (r, g, b) = match h / 60.0 {
        v if v < 1.0 => (chroma, x, 0.0),
        v if v < 2.0 => (x, chroma, 0.0),
        v if v < 3.0 => (0.0, chroma, x),
        v if v < 4.0 => (0.0, x, chroma),
        v if v < 5.0 => (x, 0.0, chroma),
        _ => (chroma, 0.0, x),
    };
    let m = l - chroma * 0.5;
    let ch = |v: f64| ((v + m) * 255.0).round().clamp(0.0, 255.0) as u8;
    Rgb::new(ch(r), ch(g), ch(b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grey_cover_falls_back_to_default_accent() {
        let mut rgba = Vec::new();
        for _ in 0..64 {
            rgba.extend_from_slice(&[60, 62, 65, 255]);
        }
        let palette = pick_from_rgba(&rgba);
        assert_eq!(palette.base, DEFAULT_ACCENT);
    }

    #[test]
    fn dark_cover_accent_is_lightened_for_wcag_contrast() {
        let mut rgba = Vec::new();
        for _ in 0..64 {
            rgba.extend_from_slice(&[12, 24, 90, 255]);
        }
        let palette = pick_from_rgba(&rgba);
        assert!(reads_on(palette.dark, &DARK_SURFACES));
        assert!(reads_on(palette.light, &LIGHT_SURFACES));
    }

    #[test]
    fn bright_cover_accent_is_darkened_for_light_theme() {
        let mut rgba = Vec::new();
        for _ in 0..64 {
            rgba.extend_from_slice(&[255, 245, 80, 255]);
        }
        let palette = pick_from_rgba(&rgba);
        assert!(reads_on(palette.dark, &DARK_SURFACES));
        assert!(reads_on(palette.light, &LIGHT_SURFACES));
    }

    #[test]
    fn empty_or_transparent_image_falls_back_cleanly() {
        assert_eq!(pick_from_rgba(&[]).base, DEFAULT_ACCENT);
        let transparent = vec![255, 0, 0, 0, 0, 255, 0, 10];
        assert_eq!(pick_from_rgba(&transparent).base, DEFAULT_ACCENT);
    }
}
