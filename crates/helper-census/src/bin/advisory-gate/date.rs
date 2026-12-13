// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Calendar days as counts since 1970-01-01, over the workspace's one day-count law.

use purrdf_xsd::temporal::{civil_from_days, days_from_civil};
use std::time::{SystemTime, UNIX_EPOCH};

/// A proleptic Gregorian day.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Day(pub(crate) i128);

impl Day {
    /// Parses `YYYY-MM-DD`; a day that does not exist on the calendar is refused.
    pub(crate) fn parse(text: &str) -> Option<Self> {
        let bytes = text.as_bytes();
        let shape = bytes.len() == 10
            && bytes[4] == b'-'
            && bytes[7] == b'-'
            && bytes
                .iter()
                .enumerate()
                .all(|(index, byte)| matches!(index, 4 | 7) || byte.is_ascii_digit());
        if !shape {
            return None;
        }
        let year: i64 = text[..4].parse().ok()?;
        let month: u8 = text[5..7].parse().ok()?;
        let day: u8 = text[8..].parse().ok()?;
        let days = days_from_civil(year, month, day);
        (civil_from_days(days) == (i128::from(year), month, day)).then_some(Self(days))
    }

    /// The current UTC day.
    pub(crate) fn today() -> Result<Self, String> {
        let seconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|error| format!("the system clock is before 1970: {error}"))?
            .as_secs();
        Ok(Self(i128::from(seconds / 86_400)))
    }

    pub(crate) fn render(self) -> String {
        let (year, month, day) = civil_from_days(self.0);
        format!("{year:04}-{month:02}-{day:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::Day;

    #[test]
    fn calendar_validity_is_exact() {
        assert!(Day::parse("2028-02-29").is_some(), "leap day");
        assert!(Day::parse("2027-02-29").is_none(), "no leap day");
        assert!(Day::parse("2026-13-01").is_none());
        assert!(Day::parse("2026-1-01").is_none());
        assert_eq!(
            Day::parse("2026-12-12").map(Day::render).as_deref(),
            Some("2026-12-12")
        );
    }
}
