use crate::{Error, Result};

/// Parses MusicSpin seek syntax into a target position in seconds, clamped to `[0.0, duration]`.
///
/// Supported forms:
/// - Absolute seconds: `"90"`, `"12.5"`
/// - Absolute `mm:ss` or `hh:mm:ss`: `"1:30"`, `"01:02:03"`
/// - Relative offset: `"+30"`, `"-10"`, `"+1:15"`, `"-0:30"`
pub fn parse_seek(input: &str, current_seconds: f64, duration_seconds: f64) -> Result<f64> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(Error::InvalidArgument("seek target cannot be empty".into()));
    }

    let (sign, rest) = if let Some(r) = trimmed.strip_prefix('+') {
        (Some(1.0), r)
    } else if let Some(r) = trimmed.strip_prefix('-') {
        (Some(-1.0), r)
    } else {
        (None, trimmed)
    };

    if rest.is_empty() || rest.starts_with('+') || rest.starts_with('-') {
        return Err(Error::InvalidArgument(format!(
            "invalid seek expression '{input}'"
        )));
    }

    let magnitude = parse_duration_part(rest)
        .ok_or_else(|| Error::InvalidArgument(format!("invalid seek expression '{input}'")))?;

    let raw = match sign {
        Some(s) => current_seconds + s * magnitude,
        None => magnitude,
    };

    let clamped = if duration_seconds > 0.0 {
        raw.clamp(0.0, duration_seconds)
    } else {
        raw.max(0.0)
    };
    Ok(clamped)
}

fn parse_duration_part(part: &str) -> Option<f64> {
    let segments: Vec<&str> = part.split(':').collect();
    match segments.as_slice() {
        [secs] => {
            let s: f64 = secs.parse().ok()?;
            if s.is_finite() && s >= 0.0 {
                Some(s)
            } else {
                None
            }
        }
        [mins, secs] => {
            let m: u64 = mins.parse().ok()?;
            let s: f64 = secs.parse().ok()?;
            if s.is_finite() && (0.0..60.0).contains(&s) {
                Some(m as f64 * 60.0 + s)
            } else {
                None
            }
        }
        [hours, mins, secs] => {
            let h: u64 = hours.parse().ok()?;
            let m: u64 = mins.parse().ok()?;
            let s: f64 = secs.parse().ok()?;
            if m < 60 && s.is_finite() && (0.0..60.0).contains(&s) {
                Some(h as f64 * 3600.0 + m as f64 * 60.0 + s)
            } else {
                None
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_absolute_and_relative_seek_expressions() {
        assert_eq!(parse_seek("90", 0.0, 300.0).unwrap(), 90.0);
        assert_eq!(parse_seek("1:30", 0.0, 300.0).unwrap(), 90.0);
        assert_eq!(parse_seek("1:02:03", 0.0, 5000.0).unwrap(), 3723.0);
        assert_eq!(parse_seek("+30", 50.0, 300.0).unwrap(), 80.0);
        assert_eq!(parse_seek("-0:30", 50.0, 300.0).unwrap(), 20.0);
        // Clamping at boundaries
        assert_eq!(parse_seek("-999", 50.0, 300.0).unwrap(), 0.0);
        assert_eq!(parse_seek("+999", 50.0, 300.0).unwrap(), 300.0);
        assert_eq!(parse_seek("999", 50.0, 300.0).unwrap(), 300.0);
    }

    #[test]
    fn rejects_malformed_seek_expressions() {
        for bad in ["", "  ", "+", "-", "++10", "--5", "1:60", "1:2:3:4", "abc", "1:ab", "NaN"] {
            assert!(parse_seek(bad, 10.0, 300.0).is_err(), "expected error for '{bad}'");
        }
    }
}
