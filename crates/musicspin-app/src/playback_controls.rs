use musicspin_core::playback::RepeatMode;

pub const VOLUME_RESOLUTION: f64 = 0.1;
pub const DECIBEL_RESOLUTION: f64 = 0.1;
pub const DECIBEL_FLOOR: f64 = -60.0;
pub const DECIBEL_BAR_MIN: f64 = DECIBEL_FLOOR - 1.0; // -61 dB = silence notch
pub const DECIBEL_BAR_MAX: f64 = 0.0;
pub const UNMUTE_LEVEL_PCT: f64 = 50.0;
pub const LOW_LEVEL_PCT: f64 = 50.0;
pub const LOW_DECIBELS: f64 = -30.0;
pub const RESTART_AFTER_SECS: f64 = 3.0;

pub fn next_repeat_mode(mode: RepeatMode) -> RepeatMode {
    match mode {
        RepeatMode::Off => RepeatMode::All,
        RepeatMode::All => RepeatMode::One,
        RepeatMode::One => RepeatMode::Off,
    }
}

pub fn repeat_mode_to_int(mode: RepeatMode) -> i32 {
    match mode {
        RepeatMode::Off => 0,
        RepeatMode::All => 1,
        RepeatMode::One => 2,
    }
}

pub fn previous_restarts(
    position_secs: f64,
    queue_index: Option<usize>,
    repeat: RepeatMode,
    is_radio: bool,
) -> bool {
    let at_first = queue_index.unwrap_or(0) == 0 && repeat != RepeatMode::All && !is_radio;
    position_secs > RESTART_AFTER_SECS || at_first
}

pub fn round_volume_pct(pct: f64) -> f64 {
    if !pct.is_finite() {
        return 0.0;
    }
    let clamped = pct.clamp(0.0, 100.0);
    ((clamped / VOLUME_RESOLUTION).round() * VOLUME_RESOLUTION * 10.0).round() / 10.0
}

pub fn round_decibels(db: f64) -> f64 {
    ((db / DECIBEL_RESOLUTION).round() * DECIBEL_RESOLUTION * 10.0).round() / 10.0
}

pub fn pct_to_db(pct: f64) -> f64 {
    if pct > 0.0 {
        20.0 * (pct / 100.0).log10()
    } else {
        f64::NEG_INFINITY
    }
}

pub fn db_to_pct(db: f64) -> f64 {
    if db.is_finite() {
        (100.0 * 10.0_f64.powf(db / 20.0)).clamp(0.0, 100.0)
    } else {
        0.0
    }
}

/// Percent as decibels to 0.1 dB: `-inf` at 0%, `0.0` only at 100%, never rounding up to `0 dB` below 100%.
pub fn decibels_of(pct: f64) -> f64 {
    if !pct.is_finite() || pct <= 0.0 {
        f64::NEG_INFINITY
    } else if pct >= 100.0 {
        0.0
    } else {
        round_decibels(pct_to_db(pct)).min(-DECIBEL_RESOLUTION)
    }
}

pub fn round_for_unit(pct: f64, in_db: bool) -> f64 {
    if in_db {
        if !pct.is_finite() || pct <= 0.0 {
            0.0
        } else if pct >= 100.0 {
            100.0
        } else {
            db_to_pct(decibels_of(pct))
        }
    } else {
        round_volume_pct(pct)
    }
}

pub fn volume_bar_value(pct: f64, in_db: bool) -> f64 {
    if !in_db {
        pct.clamp(0.0, 100.0)
    } else if pct <= 0.0 {
        DECIBEL_BAR_MIN
    } else {
        decibels_of(pct).max(DECIBEL_FLOOR)
    }
}

pub fn volume_to_bar_fraction(pct: f64, in_db: bool) -> f32 {
    if !in_db {
        (pct / 100.0).clamp(0.0, 1.0) as f32
    } else {
        let v = volume_bar_value(pct, true);
        ((v - DECIBEL_BAR_MIN) / (DECIBEL_BAR_MAX - DECIBEL_BAR_MIN)).clamp(0.0, 1.0) as f32
    }
}

pub fn bar_fraction_to_volume_pct(frac: f32, in_db: bool) -> f64 {
    let f = f64::from(frac.clamp(0.0, 1.0));
    if !in_db {
        round_volume_pct((f * 100.0).round())
    } else {
        let db = (DECIBEL_BAR_MIN + f * (DECIBEL_BAR_MAX - DECIBEL_BAR_MIN)).round();
        if db <= DECIBEL_BAR_MIN {
            0.0
        } else {
            db_to_pct(db.min(DECIBEL_BAR_MAX))
        }
    }
}

/// Steps from `current` by `delta` to the next round multiple in the active display unit
/// (matching MusicSpin's `Steps.Next`: e.g. `37.5 + 1 -> 38`, `37.5 - 1 -> 37`).
pub fn step_volume_pct(current_pct: f64, delta: f64, in_db: bool) -> f64 {
    if delta == 0.0 {
        return current_pct;
    }
    let bar = volume_bar_value(current_pct, in_db);
    let mag = delta.abs();
    let eps = 1e-6;
    let next_bar = if delta > 0.0 {
        (((bar / mag) + eps).floor() + 1.0) * mag
    } else {
        (((bar / mag) - eps).ceil() - 1.0) * mag
    };
    if !in_db {
        round_volume_pct(next_bar.clamp(0.0, 100.0))
    } else {
        let clamped = next_bar.clamp(DECIBEL_BAR_MIN, DECIBEL_BAR_MAX);
        if clamped <= DECIBEL_BAR_MIN {
            0.0
        } else {
            db_to_pct(clamped)
        }
    }
}

/// 0 = silent/muted, 1 = low (<50% or <-30 dB), 2 = full.
pub fn volume_icon_state(pct: f64, muted: bool, in_db: bool) -> i32 {
    if muted || pct <= 0.0 {
        return 0;
    }
    let is_low = if in_db {
        volume_bar_value(pct, true) < LOW_DECIBELS
    } else {
        pct < LOW_LEVEL_PCT
    };
    if is_low { 1 } else { 2 }
}

fn format_one_decimal(value: f64) -> String {
    let rounded = (value * 10.0).round() / 10.0;
    if (rounded - rounded.round()).abs() < 1e-6 {
        format!("{}", rounded.round() as i64)
    } else {
        format!("{rounded:.1}")
    }
}

pub fn format_volume(pct: f64, in_db: bool) -> String {
    if !in_db {
        format!("{}%", format_one_decimal(round_volume_pct(pct)))
    } else if pct <= 0.0 {
        "−∞ dB".to_string()
    } else {
        let db = decibels_of(pct);
        if db == 0.0 {
            "0 dB".to_string()
        } else {
            format!("−{} dB", format_one_decimal(-db))
        }
    }
}

/// MusicSpin-parity typed volume parser (`TypedValues.TryVolume`).
/// Accepts percent (`37`, `37.5`, `37%`, `+5`, `-10%`, CLI fractions `0.37`, `+0.1`)
/// and decibels (`-12 dB`, `-12.5 dB`, `0 dB`, `-inf dB`, `-∞ dB`, `+3 dB`, and bare dB when `in_db == true`).
pub fn parse_typed_volume(text: &str, current_pct: f64, in_db: bool) -> Option<f64> {
    let cleaned = text.trim().replace(',', ".").replace('−', "-");
    if cleaned.is_empty() {
        return None;
    }

    let lower = cleaned.to_lowercase();
    let has_pct = lower.ends_with('%');
    let has_db = lower.ends_with("db");

    if has_pct {
        return parse_percent_expr(cleaned[..cleaned.len() - 1].trim(), true, current_pct);
    }
    if has_db {
        return parse_decibel_expr(cleaned[..cleaned.len() - 2].trim(), current_pct);
    }
    if in_db {
        if let Some(v) = parse_decibel_expr(&cleaned, current_pct) {
            return Some(v);
        }
    }
    parse_percent_expr(&cleaned, false, current_pct)
}

fn parse_percent_expr(expr: &str, explicit_pct: bool, current_pct: f64) -> Option<f64> {
    let (sign, rest) = if let Some(r) = expr.strip_prefix('+') {
        (Some('+'), r.trim())
    } else if let Some(r) = expr.strip_prefix('-') {
        (Some('-'), r.trim())
    } else {
        (None, expr)
    };
    if rest.is_empty() || rest.starts_with('+') || rest.starts_with('-') {
        return None;
    }
    let mut n: f64 = rest.parse().ok()?;
    if !n.is_finite() || n < 0.0 {
        return None;
    }
    // CLI fractions like "0.37" or "+0.1" (when no explicit '%' and contains '.')
    if !explicit_pct && rest.contains('.') && n <= 1.0 {
        n *= 100.0;
    }
    match sign {
        Some('+') => Some(round_volume_pct((current_pct + n).clamp(0.0, 100.0))),
        Some('-') => Some(round_volume_pct((current_pct - n).clamp(0.0, 100.0))),
        _ => {
            if n > 100.0 {
                None
            } else {
                Some(round_volume_pct(n))
            }
        }
    }
}

fn parse_decibel_expr(expr: &str, current_pct: f64) -> Option<f64> {
    let (sign, rest) = if let Some(r) = expr.strip_prefix('+') {
        (Some('+'), r.trim())
    } else if let Some(r) = expr.strip_prefix('-') {
        (Some('-'), r.trim())
    } else {
        (None, expr)
    };
    let lower = rest.to_lowercase();
    let is_inf = lower == "inf" || rest == "∞";
    let n = if is_inf {
        0.0
    } else {
        if rest.is_empty() || rest.starts_with('+') || rest.starts_with('-') {
            return None;
        }
        let v: f64 = rest.parse().ok()?;
        if !v.is_finite() || v < 0.0 {
            return None;
        }
        v
    };

    match sign {
        Some('+') => {
            if is_inf {
                return None;
            }
            let from = if current_pct > 0.0 {
                pct_to_db(current_pct)
            } else {
                DECIBEL_FLOOR
            };
            let target_db = round_decibels(from + n).min(DECIBEL_BAR_MAX);
            Some(db_to_pct(target_db))
        }
        Some('-') => {
            if is_inf {
                Some(0.0)
            } else {
                Some(db_to_pct(round_decibels(-n)))
            }
        }
        _ => {
            // Only "0" / "0 dB" is valid unsigned (above 0 dB is >100% and refused)
            if !is_inf && n == 0.0 {
                Some(100.0)
            } else {
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeat_cycle_and_smart_previous_match_musicspin() {
        assert_eq!(next_repeat_mode(RepeatMode::Off), RepeatMode::All);
        assert_eq!(next_repeat_mode(RepeatMode::All), RepeatMode::One);
        assert_eq!(next_repeat_mode(RepeatMode::One), RepeatMode::Off);

        // Past 3 seconds always restarts current track
        assert!(previous_restarts(3.5, Some(2), RepeatMode::Off, false));
        // Under 3 seconds on track 2 goes to previous track
        assert!(!previous_restarts(1.2, Some(2), RepeatMode::Off, false));
        // On first track with Repeat::Off restarts; with Repeat::All wraps to last track
        assert!(previous_restarts(0.5, Some(0), RepeatMode::Off, false));
        assert!(!previous_restarts(0.5, Some(0), RepeatMode::All, false));
    }

    #[test]
    fn volume_percent_and_decibel_conversions_match_musicspin() {
        assert_eq!(format_volume(100.0, false), "100%");
        assert_eq!(format_volume(37.5, false), "37.5%");
        assert_eq!(format_volume(0.0, false), "0%");

        assert_eq!(format_volume(100.0, true), "0 dB");
        assert_eq!(format_volume(0.0, true), "−∞ dB");
        // 99.9% must NEVER round up to bit-perfect 0 dB
        assert_eq!(decibels_of(99.9), -0.1);
        assert_eq!(format_volume(99.9, true), "−0.1 dB");
        // 50% ≈ -6.0 dB
        assert!((decibels_of(50.0) - (-6.0)).abs() < 0.11);

        // Speaker 3-state thresholds
        assert_eq!(volume_icon_state(80.0, true, false), 0);
        assert_eq!(volume_icon_state(0.0, false, false), 0);
        assert_eq!(volume_icon_state(49.9, false, false), 1);
        assert_eq!(volume_icon_state(50.0, false, false), 2);
        // In dB mode, -30 dB is the midpoint threshold
        assert_eq!(volume_icon_state(db_to_pct(-31.0), false, true), 1);
        assert_eq!(volume_icon_state(db_to_pct(-29.0), false, true), 2);

        // Bar fraction round-trip in both modes
        assert!((volume_to_bar_fraction(100.0, true) - 1.0).abs() < 1e-6);
        assert!((volume_to_bar_fraction(0.0, true) - 0.0).abs() < 1e-6);
        assert_eq!(bar_fraction_to_volume_pct(0.0, true), 0.0);
        assert!((bar_fraction_to_volume_pct(1.0, true) - 100.0).abs() < 1e-6);
        assert_eq!(bar_fraction_to_volume_pct(0.5, false), 50.0);
    }

    #[test]
    fn volume_stepping_and_typed_parsing_handle_happy_and_unhappy_inputs() {
        // Stepping snaps to next round integer
        assert_eq!(step_volume_pct(37.5, 1.0, false), 38.0);
        assert_eq!(step_volume_pct(37.5, -1.0, false), 37.0);
        assert_eq!(step_volume_pct(38.0, 1.0, false), 39.0);
        assert_eq!(step_volume_pct(98.0, 5.0, false), 100.0);
        assert_eq!(step_volume_pct(2.0, -5.0, false), 0.0);

        // Decibel stepping: below -60 dB steps to 0%, up from 0% steps to -60 dB
        assert_eq!(step_volume_pct(db_to_pct(-60.0), -1.0, true), 0.0);
        assert!((decibels_of(step_volume_pct(0.0, 1.0, true)) - (-60.0)).abs() < 0.15);

        // Typed percent & CLI fractions
        assert_eq!(parse_typed_volume("37", 50.0, false), Some(37.0));
        assert_eq!(parse_typed_volume("37,5%", 50.0, false), Some(37.5));
        assert_eq!(parse_typed_volume("0.37", 50.0, false), Some(37.0));
        assert_eq!(parse_typed_volume("+5", 50.0, false), Some(55.0));
        assert_eq!(parse_typed_volume("-10%", 50.0, false), Some(40.0));
        assert_eq!(parse_typed_volume("+0.1", 50.0, false), Some(60.0));
        // Over 100 refused
        assert_eq!(parse_typed_volume("105", 50.0, false), None);

        // Typed decibels in both modes
        assert_eq!(parse_typed_volume("0 dB", 50.0, false), Some(100.0));
        assert_eq!(parse_typed_volume("-inf dB", 50.0, true), Some(0.0));
        assert_eq!(parse_typed_volume("−∞ dB", 50.0, true), Some(0.0));
        let minus_6 = parse_typed_volume("-6 dB", 100.0, false).unwrap();
        assert!((minus_6 - 50.12).abs() < 0.2);
        let plus_3 = parse_typed_volume("+3", 0.0, true).unwrap();
        assert!((decibels_of(plus_3) - (-57.0)).abs() < 0.15);
        // Explicit '%' inside dB mode still parses as percent
        assert_eq!(parse_typed_volume("40%", 100.0, true), Some(40.0));
        // Above 0 dB or garbage refused
        assert_eq!(parse_typed_volume("3 dB", 50.0, true), None);
        assert_eq!(parse_typed_volume("+inf dB", 50.0, true), None);
        assert_eq!(parse_typed_volume("loud", 50.0, false), None);
    }

    #[test]
    fn volume_and_previous_edge_cases_cover_boundaries_and_invalid_inputs() {
        // Smart previous exact 3.0s boundary and Radio on index 0
        assert!(!previous_restarts(3.0, Some(1), RepeatMode::Off, false));
        assert!(previous_restarts(3.01, Some(1), RepeatMode::Off, false));
        assert!(!previous_restarts(0.5, Some(0), RepeatMode::Off, true));
        assert!(previous_restarts(0.5, None, RepeatMode::Off, false));

        // Repeat mode int mapping
        assert_eq!(repeat_mode_to_int(RepeatMode::Off), 0);
        assert_eq!(repeat_mode_to_int(RepeatMode::All), 1);
        assert_eq!(repeat_mode_to_int(RepeatMode::One), 2);

        // Non-finite / boundary rounding
        assert_eq!(round_volume_pct(f64::NAN), 0.0);
        assert_eq!(round_volume_pct(-5.0), 0.0);
        assert_eq!(round_volume_pct(150.0), 100.0);
        assert_eq!(round_for_unit(f64::NAN, true), 0.0);
        assert_eq!(round_for_unit(100.0, true), 100.0);
        assert!(round_for_unit(99.95, true) < 100.0);

        // Stepping edge cases: delta 0 is no-op; stepping down at 0 stays 0; stepping up at 100 stays 100
        assert_eq!(step_volume_pct(42.5, 0.0, false), 42.5);
        assert_eq!(step_volume_pct(0.0, -1.0, false), 0.0);
        assert_eq!(step_volume_pct(100.0, 1.0, false), 100.0);
        assert_eq!(step_volume_pct(100.0, 1.0, true), 100.0);
        assert_eq!(step_volume_pct(0.0, -1.0, true), 0.0);

        // Typed volume edge cases: empty, double signs, boundaries, CLI fractions 0.0 & 1.0
        assert_eq!(parse_typed_volume("", 50.0, false), None);
        assert_eq!(parse_typed_volume("   ", 50.0, true), None);
        assert_eq!(parse_typed_volume("--5", 50.0, false), None);
        assert_eq!(parse_typed_volume("++5 dB", 50.0, true), None);
        assert_eq!(parse_typed_volume("0", 50.0, false), Some(0.0));
        assert_eq!(parse_typed_volume("100%", 50.0, true), Some(100.0));
        assert_eq!(parse_typed_volume("100.1%", 50.0, false), None);
        assert_eq!(parse_typed_volume("0.0", 50.0, false), Some(0.0));
        assert_eq!(parse_typed_volume("1.0", 50.0, false), Some(100.0));
        assert_eq!(parse_typed_volume("0", 50.0, true), Some(100.0)); // bare 0 in dB mode = 0 dB = 100%
    }
}
