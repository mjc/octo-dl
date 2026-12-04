//! Formatting helpers for human-readable byte sizes and durations.

use std::fmt;
use std::time::Duration;

/// Display wrapper for a human-readable byte count (B, KB, MB, GB).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteSize(u64);

#[must_use]
pub const fn format_bytes(bytes: u64) -> ByteSize {
    ByteSize(bytes)
}

impl fmt::Display for ByteSize {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_formatted_bytes(f, self.0)
    }
}

/// Appends a human-readable byte count to an existing string without creating
/// a temporary formatted byte string.
///
/// # Panics
///
/// Panics only if writing to the in-memory `String` fails, which cannot happen
/// for the standard `String` implementation.
pub fn push_formatted_bytes(out: &mut String, bytes: u64) {
    write_formatted_bytes(out, bytes).expect("writing formatted bytes to a string should not fail");
}

fn write_formatted_bytes(out: &mut impl fmt::Write, bytes: u64) -> fmt::Result {
    let parts = ByteParts::new(bytes);
    push_decimal(out, parts.whole)?;
    if let Some(fraction) = parts.fraction {
        out.write_char('.')?;
        out.write_char(char::from(b'0' + fraction / 10))?;
        out.write_char(char::from(b'0' + fraction % 10))?;
    }
    out.write_char(' ')?;
    out.write_str(parts.unit)
}

const KB: u64 = 1024;
const MB: u64 = KB * 1024;
const GB: u64 = MB * 1024;

#[derive(Clone, Copy)]
pub(crate) struct ByteParts {
    pub(crate) whole: u64,
    pub(crate) fraction: Option<u8>,
    pub(crate) unit: &'static str,
}

impl ByteParts {
    pub(crate) fn new(bytes: u64) -> Self {
        let (unit_bytes, unit) = if bytes >= GB {
            (GB, "GB")
        } else if bytes >= MB {
            (MB, "MB")
        } else if bytes >= KB {
            (KB, "KB")
        } else {
            return Self {
                whole: bytes,
                fraction: None,
                unit: "B",
            };
        };
        let scaled =
            ((u128::from(bytes) * 100) + (u128::from(unit_bytes) / 2)) / u128::from(unit_bytes);
        Self {
            whole: u64::try_from(scaled / 100).expect("scaled byte count fits in u64"),
            fraction: Some((scaled % 100) as u8),
            unit,
        }
    }

    #[cfg(any(feature = "tui", test))]
    pub(crate) const fn width(&self) -> usize {
        decimal_len(self.whole) + if self.fraction.is_some() { 3 } else { 0 } + 1 + self.unit.len()
    }

    #[cfg(any(feature = "tui", test))]
    pub(crate) const fn fraction_digits(&self) -> Option<[u8; 2]> {
        let Some(fraction) = self.fraction else {
            return None;
        };
        Some([b'0' + (fraction / 10), b'0' + (fraction % 10)])
    }

    #[cfg(any(feature = "tui", test))]
    pub(crate) fn push_to(&self, out: &mut String) {
        let mut buf = [0_u8; 20];
        out.push_str(decimal_str(self.whole, &mut buf));
        if let Some(digits) = self.fraction_digits() {
            out.push('.');
            out.push(char::from(digits[0]));
            out.push(char::from(digits[1]));
        }
        out.push(' ');
        out.push_str(self.unit);
    }
}

#[cfg(any(feature = "tui", test))]
pub(crate) const fn percent(downloaded: u64, size: u64) -> u64 {
    if size == 0 {
        0
    } else {
        let value = downloaded.saturating_mul(100).saturating_div(size);
        if value > 100 { 100 } else { value }
    }
}

#[cfg(any(feature = "tui", test))]
pub(crate) const fn decimal_len(value: u64) -> usize {
    if value == 0 {
        1
    } else {
        value.ilog10() as usize + 1
    }
}

pub(crate) fn decimal_str(value: u64, buf: &mut [u8; 20]) -> &str {
    let mut value = value;
    let mut index = buf.len();
    loop {
        index -= 1;
        buf[index] = b'0' + (value % 10) as u8;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    std::str::from_utf8(&buf[index..]).expect("decimal digits are valid UTF-8")
}

fn push_decimal(out: &mut impl fmt::Write, value: u64) -> fmt::Result {
    let mut buf = [0_u8; 20];
    out.write_str(decimal_str(value, &mut buf))
}

/// Formats a duration as a human-readable string (e.g. "5.0s", "1m 05s", "1h 01m 05s").
#[must_use]
pub fn format_duration(d: Duration) -> String {
    let secs = d.as_secs();
    if secs >= 3600 {
        format!(
            "{}h {:02}m {:02}s",
            secs / 3600,
            (secs % 3600) / 60,
            secs % 60
        )
    } else if secs >= 60 {
        format!("{}m {:02}s", secs / 60, secs % 60)
    } else {
        format!("{}.{:01}s", secs, d.subsec_millis() / 100)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_bytes_formats_units() {
        assert_eq!(format_bytes(500).to_string(), "500 B");
        assert_eq!(format_bytes(1024).to_string(), "1.00 KB");
        assert_eq!(format_bytes(1536).to_string(), "1.50 KB");
        assert_eq!(format_bytes(1_048_576).to_string(), "1.00 MB");
        assert_eq!(format_bytes(1_073_741_824).to_string(), "1.00 GB");
    }

    #[test]
    fn format_duration_units() {
        assert_eq!(format_duration(Duration::from_secs(5)), "5.0s");
        assert_eq!(format_duration(Duration::from_secs(65)), "1m 05s");
        assert_eq!(format_duration(Duration::from_secs(3665)), "1h 01m 05s");
    }

    #[test]
    fn format_bytes_formats_zero() {
        assert_eq!(format_bytes(0).to_string(), "0 B");
    }

    #[test]
    fn push_formatted_bytes_appends_without_replacing_prefix() {
        let mut out = String::from("Verified: ");

        push_formatted_bytes(&mut out, 1536);

        assert_eq!(out, "Verified: 1.50 KB");
    }

    #[test]
    fn format_bytes_returns_display_wrapper() {
        fn assert_display(_: impl std::fmt::Display) {}

        let label = format_bytes(42);

        assert_display(label);
        assert_eq!(format!("{label}/s"), "42 B/s");
    }

    #[test]
    fn format_bytes_formats_exact_boundaries() {
        assert_eq!(format_bytes(1024).to_string(), "1.00 KB");
        assert_eq!(format_bytes(1_048_576).to_string(), "1.00 MB");
        assert_eq!(format_bytes(1_073_741_824).to_string(), "1.00 GB");
    }

    #[test]
    fn format_duration_zero() {
        assert_eq!(format_duration(Duration::ZERO), "0.0s");
    }

    #[test]
    fn format_duration_subsecond() {
        assert_eq!(format_duration(Duration::from_millis(500)), "0.5s");
    }

    mod property_tests {
        use super::*;
        use proptest::{collection::vec, prelude::*};

        fn short_ascii_string() -> impl Strategy<Value = String> {
            vec(proptest::char::range(' ', '~'), 0..24)
                .prop_map(|chars| chars.into_iter().collect())
        }

        proptest! {
            #[test]
            fn push_formatted_bytes_preserves_prefix_and_matches_display(
                prefix in short_ascii_string(),
                bytes in any::<u64>(),
            ) {
                let mut out = prefix.clone();
                push_formatted_bytes(&mut out, bytes);

                assert_eq!(out, format!("{prefix}{}", format_bytes(bytes)));
            }

            #[test]
            fn format_bytes_selects_expected_unit_suffix(bytes in any::<u64>()) {
                let formatted = format_bytes(bytes).to_string();
                let suffix = match bytes {
                    b if b >= GB => " GB",
                    b if b >= MB => " MB",
                    b if b >= KB => " KB",
                    _ => " B",
                };

                assert!(formatted.ends_with(suffix), "{formatted} should end with {suffix}");
            }

            #[test]
            fn format_bytes_below_kilobyte_stays_exact(bytes in 0u64..KB) {
                assert_eq!(format_bytes(bytes).to_string(), format!("{bytes} B"));
            }

            #[test]
            fn format_duration_sub_minute_matches_tenths(
                secs in 0u64..60,
                millis in 0u32..1000,
            ) {
                let duration = Duration::from_secs(secs) + Duration::from_millis(u64::from(millis));
                assert_eq!(
                    format_duration(duration),
                    format!("{secs}.{:01}s", millis / 100),
                );
            }

            #[test]
            fn format_duration_minutes_match_expected_pattern(
                minutes in 1u64..60,
                seconds in 0u64..60,
            ) {
                let duration = Duration::from_secs((minutes * 60) + seconds);
                assert_eq!(
                    format_duration(duration),
                    format!("{minutes}m {seconds:02}s"),
                );
            }

            #[test]
            fn format_duration_hours_match_expected_pattern(
                hours in 1u64..1000,
                minutes in 0u64..60,
                seconds in 0u64..60,
            ) {
                let duration =
                    Duration::from_secs((hours * 3600) + (minutes * 60) + seconds);
                assert_eq!(
                    format_duration(duration),
                    format!("{hours}h {minutes:02}m {seconds:02}s"),
                );
            }
        }
    }
}
