// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The XSD temporal value space: `dateTime`, `date`, `time`, `duration` (with
//! its `dayTimeDuration`/`yearMonthDuration` subtypes), and the Gregorian family
//! (`gYear`, `gMonth`, `gDay`, `gYearMonth`, `gMonthDay`).
//!
//! Comparison follows XSD's **partial order**: dateTime/date/time values carry an
//! optional timezone; a value without a timezone is compared against one with a
//! timezone via the ±14:00 rule, which is **indeterminate** (`None`) in the
//! overlap. `duration` has a two-component (months, seconds) partial order: a pair
//! like `P1M` vs `P30D` is genuinely incomparable. The hand-rolled calendar uses a
//! proleptic Gregorian day count (valid for negative years), no external deps.
//!
//! # Duration ↔ calendar arithmetic: two call surfaces, one dispatch path
//!
//! This module exposes two surfaces for adding/subtracting a duration against a
//! calendar value. The F&O-named single-component functions
//! (`add_year_month_duration_to_datetime`, `add_day_time_duration_to_date`, and
//! their seven siblings) stay published for callers who hold a duration statically
//! known to be `yearMonthDuration`- or `dayTimeDuration`-shaped and want F&O's own
//! operator names. The general `add_duration_to_{datetime,date,time}` /
//! `subtract_duration_from_{datetime,date,time}` functions accept any
//! `xsd:duration` value — including one whose months AND seconds components are
//! both nonzero, which no single-component function can order correctly — and are
//! the functions a caller dispatching on a bare `xsd:duration` tag should call.
//! The single-component functions are deliberately kept even where nothing in this
//! workspace calls them: they remain the published F&O surface of the crate, not
//! dead code.
//!
//! `add_duration_to_gregorian` / `subtract_duration_from_gregorian` complete the
//! same general family for the five Gregorian types (`gYearMonth`, `gYear`,
//! `gMonth`, `gMonthDay`, `gDay`), which F&O does not define single-component
//! operators for at all. They refuse rather than fabricate an absent field —
//! see [`add_duration_to_gregorian`]'s own doc for the one deliberate,
//! spec-justified exception.

use std::cmp::Ordering;

use crate::datatype::XsdDatatype;
use crate::exact::{Decimal, Integer};
use crate::value::{XsdError, XsdValue};

/// Maximum timezone offset magnitude in minutes (±14:00).
const MAX_TZ_MIN: i32 = 14 * 60;
/// ±14:00 expressed in seconds, for the no-timezone comparison bound.
const TZ_BOUND_SECS: i128 = 14 * 3600;

mod precision;
pub use precision::{CivilPrecision, InstantOrder, PrecisionError, PrecisionInterval};
const SECS_PER_DAY: i128 = 86_400;
/// A leap year, used only by the test sweeps below to look up February's
/// maximum length (29) via [`days_in_month`] when sizing a sweep — not a
/// probe: `gMonthDay` year-independence is decided by [`gmonthday_shift`]'s
/// full-period anchor walk, not by a curated set of probe years (see that
/// function's doc for why a bounded probe set was retired outright).
#[cfg(test)]
const A_LEAP_YEAR: i64 = 2000;
/// One full Gregorian leap cycle of candidate anchor years for
/// [`gmonthday_shift`]'s year-independence oracle. The proleptic Gregorian
/// leap rule (`year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)`) has an
/// EXACT period of 400 years — `leap(Y) == leap(Y + 400)` for every `Y`,
/// because 400 is a multiple of 4, of 100, and of 400 simultaneously — so
/// scanning every anchor year in any one window of exactly 400 consecutive
/// years is scanning every anchor year that exists: a disagreement produced
/// by some anchor outside this window is, by periodicity, reproduced by the
/// congruent anchor inside it. `2000..=2399` is one such window, chosen only
/// to keep the walk's intermediate `i64` values small and distinct from any
/// of this module's other named years; any other 400-consecutive-year window
/// decides every case identically.
const GMONTHDAY_ANCHOR_YEARS: std::ops::RangeInclusive<i64> = 2000..=2399;

/// `xsd:dateTime`.
#[derive(Debug, Clone)]
pub struct DateTime {
    year: i64,
    month: u8,
    day: u8,
    hour: u8,
    minute: u8,
    second: Decimal,
    /// Timezone offset in minutes; `None` = no timezone.
    tz: Option<i32>,
}

impl thin_rust_error::StructuredError for DateTime {
    thin_rust_error::error_visit! {
        @record self { year, month, day, hour, minute, second, tz } => "xsd-date-time" {
            "year" => Signed(i128::from(self.year)), "month" => Unsigned(u128::from(self.month)),
            "day" => Unsigned(u128::from(self.day)), "hour" => Unsigned(u128::from(self.hour)),
            "minute" => Unsigned(u128::from(self.minute)), "second" => Record(&self.second),
            "timezone_minutes" => Value(self.tz.map_or(thin_rust_error::ErrorValue::Absent,
                |value| thin_rust_error::ErrorValue::Signed(i128::from(value)))),
        }
    }
}

/// `xsd:date`.
#[derive(Debug, Clone)]
pub struct Date {
    year: i64,
    month: u8,
    day: u8,
    tz: Option<i32>,
}

/// `xsd:time`.
#[derive(Debug, Clone)]
pub struct Time {
    hour: u8,
    minute: u8,
    second: Decimal,
    tz: Option<i32>,
}

/// `xsd:duration` and its `dayTimeDuration`/`yearMonthDuration` subtypes. The value
/// space is the pair (months, seconds); `datatype` records which lexical subtype it
/// was parsed as (for `canonical_lexical` and `datatype()`).
#[derive(Debug, Clone)]
pub struct Duration {
    months: i64,
    seconds: Decimal,
    datatype: XsdDatatype,
}

/// Which of a `Duration`'s two components carry a nonzero value. `range.rs` states
/// the fact this classification exists to encode once instead of scattering it:
/// "The `duration` family is ONE space because the `xsd:dayTimeDuration` and
/// `xsd:yearMonthDuration` value spaces overlap at the zero duration." A
/// division-commensurability rule (or any other duration-group operator) that
/// branches on `Shape` — via a `match` on `(Shape, Shape)`, never a derived `Ord` +
/// `max` — cannot invent an ordering between `Months` and `Seconds`, which are
/// genuinely incomparable summands of the direct sum `D = Y ⊕ T`.
#[cfg_attr(test, derive(Debug))]
#[derive(Clone, Copy, PartialEq, Eq)]
enum Shape {
    /// Both components are zero — the point where the two summands meet.
    Zero,
    /// Only the months component is nonzero.
    Months,
    /// Only the seconds component is nonzero.
    Seconds,
    /// Both components are nonzero; no single summand describes the value.
    Mixed,
}

impl Duration {
    /// Heap retained by the exact seconds component.
    #[must_use]
    pub fn owned_heap_bytes(&self) -> u64 {
        self.seconds.heap_bytes()
    }
    /// The single construction point for every `Duration` value, in this module
    /// AND for any external caller that holds a `(months, seconds)` pair it
    /// computed by hand. Public precisely so such a caller — the motivating one
    /// being an aggregate fold that accumulates raw `(months, seconds)`
    /// components across many rows before ever needing a `Duration` at all
    /// (folding through this constructor at every intermediate row would wrongly
    /// reject a running total that is momentarily mixed-sign even though the
    /// FINAL total is not, since the value space's sign-coherence rule is a
    /// property of the result, not of every partial sum on the way to it) — can
    /// still validate its own final pair through the exact same two invariants
    /// every other `Duration`, whether parsed or computed by this module's own
    /// arithmetic, already goes through. There is no other way to build a
    /// `Duration` from raw components: the fields stay private and this crate
    /// exposes no raw-mantissa constructor for [`Decimal`] either, so an invalid
    /// pair is simply unconstructible, from inside this module or out.
    ///
    /// Enforces two invariants so that every other function on `Duration` — most
    /// importantly [`Duration::canonical_lexical`] — is correct by construction
    /// rather than merely aspirational:
    ///
    /// - **Sign coherence.** XSD 1.1 Part 2 §3.3.6 defines the duration value space
    ///   as the pair `(months, seconds)` with both components non-negative or both
    ///   non-positive; a pair with strictly opposite signs lies outside the range of
    ///   the lexical mapping, so there is no correct string to emit for it —
    ///   `canonical_lexical` would render `(months: 12, seconds: -86400)` as
    ///   `"-P1Y1D"`, which *denotes* `(-12, -86400)`, a silently wrong value. Making
    ///   such a pair unconstructible is cheaper and safer than trying to render it.
    /// - **Tag/component coherence.** The same pattern-facet rule `parse_duration`
    ///   enforces on the lexical form (XSD 1.1 Part 2 §3.4.26–§3.4.27): a value
    ///   tagged `yearMonthDuration` must have a zero `seconds` component, and one
    ///   tagged `dayTimeDuration` must have a zero `months` component. Applying the
    ///   rule here as well means a `Duration` can never be *computed* into a state
    ///   `parse_duration` would refuse to parse.
    ///
    /// # Examples
    ///
    /// ```
    /// use purrdf_xsd::XsdDatatype;
    /// use purrdf_xsd::exact::{Decimal, Integer};
    /// use purrdf_xsd::temporal::Duration;
    ///
    /// // 12 months, zero seconds: sign-coherent (seconds is zero, so only the
    /// // months sign matters), constructs fine.
    /// let d = Duration::new(12, Decimal::from_integer(Integer::from_i128(0)), XsdDatatype::Duration).unwrap();
    /// assert_eq!(d.canonical_lexical(), "P1Y");
    ///
    /// // 1 month against -1 second: strictly opposite signs lie outside the
    /// // value space's lexical mapping, so construction is refused outright
    /// // rather than rendering a wrong string.
    /// let neg_one_sec = Decimal::from_integer(Integer::from_i128(-1));
    /// assert!(Duration::new(1, neg_one_sec, XsdDatatype::Duration).is_err());
    /// ```
    pub fn new(months: i64, seconds: Decimal, datatype: XsdDatatype) -> Result<Self, XsdError> {
        let m_sign = i128::from(months.signum());
        let s_sign = i128::from(seconds.signum());
        if m_sign != 0 && s_sign != 0 && m_sign != s_sign {
            return Err(arith_overflow(
                datatype,
                "duration months and seconds components have differing signs",
            ));
        }
        match datatype {
            XsdDatatype::YearMonthDuration if !seconds.is_zero() => {
                return Err(arith_overflow(
                    datatype,
                    "yearMonthDuration must have a zero seconds component",
                ));
            }
            XsdDatatype::DayTimeDuration if months != 0 => {
                return Err(arith_overflow(
                    datatype,
                    "dayTimeDuration must have a zero months component",
                ));
            }
            _ => {}
        }
        Ok(Self {
            months,
            seconds,
            datatype,
        })
    }

    /// The originating XSD datatype (`Duration`/`DayTimeDuration`/`YearMonthDuration`).
    #[must_use]
    pub fn datatype(&self) -> XsdDatatype {
        self.datatype
    }

    /// The months component of the (months, seconds) value pair.
    #[must_use]
    pub fn months(&self) -> i64 {
        self.months
    }

    /// The seconds component (exact, may carry a fractional part) of the (months,
    /// seconds) value pair.
    #[must_use]
    pub fn seconds(&self) -> Decimal {
        self.seconds.clone()
    }

    /// Borrow the exact seconds without allocating a second coefficient.
    #[must_use]
    pub const fn seconds_ref(&self) -> &Decimal {
        &self.seconds
    }

    /// Classify which of `self`'s two components are nonzero. See [`Shape`].
    /// `Decimal::is_zero` is mantissa-only and scale-insensitive, so this
    /// classification is unaffected by which scale `self.seconds` happens to carry.
    fn shape(&self) -> Shape {
        match (self.months == 0, self.seconds.is_zero()) {
            (true, true) => Shape::Zero,
            (false, true) => Shape::Months,
            (true, false) => Shape::Seconds,
            (false, false) => Shape::Mixed,
        }
    }

    /// Canonical lexical form `[-]PnYnMnDTnHnMnS` (general duration grammar).
    #[must_use]
    pub fn canonical_lexical(&self) -> String {
        self.to_string()
    }
}

impl core::fmt::Display for Duration {
    fn fmt(&self, out: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let prepared =
            prepare_duration_text(self, &mut |_| Ok(())).map_err(|_| core::fmt::Error)?;
        core::fmt::Display::fmt(&prepared, out)
    }
}

/// `xsd:gYear`, `xsd:gMonth`, `xsd:gDay`, `xsd:gYearMonth`, `xsd:gMonthDay`.
///
/// Fields absent for a given type are `None`; `datatype` records which of the five
/// Gregorian datatypes this value belongs to.
#[derive(Debug, Clone)]
pub struct Gregorian {
    year: Option<i64>,
    month: Option<u8>,
    day: Option<u8>,
    tz: Option<i32>,
    datatype: XsdDatatype,
}

impl Gregorian {
    /// The originating XSD Gregorian datatype.
    #[must_use]
    pub fn datatype(&self) -> XsdDatatype {
        self.datatype
    }

    /// Whether the value carries a timezone.
    pub(crate) const fn has_timezone(&self) -> bool {
        self.tz.is_some()
    }
}

/// Cast a calendar value under XPath F&O 3.1 §19.1.4.
///
/// The timezone is preserved, including its absence. A date gains midnight;
/// a dateTime loses the fields absent from the target. Partial dates and times
/// cannot supply missing calendar fields, so only their identity casts succeed.
/// Returns `None` for an unsupported pair and a typed error if a normalized
/// end-of-day date exceeds the supported year range.
///
/// <https://www.w3.org/TR/xpath-functions-31/#casting-to-datetimes>
pub fn cast_calendar(source: &XsdValue, target: XsdDatatype) -> Result<Option<XsdValue>, XsdError> {
    cast_calendar_admitted(source, target, &mut |_| Ok(()))
}

fn copy_exact_seconds_admitted(
    second: &Decimal,
    admit: &mut impl FnMut(
        crate::exact::cost::NumericOperationLayout,
    ) -> Result<(), crate::bigint::LimbScratchError>,
) -> Result<Decimal, XsdError> {
    use crate::bigint::LimbScratchError::SizeOverflow;
    let bytes =
        usize::try_from(second.heap_bytes()).map_err(|_| XsdError::Storage(SizeOverflow))?;
    admit(
        crate::exact::cost::NumericOperationLayout::bytes(bytes, bytes)
            .map_err(XsdError::Storage)?,
    )
    .map_err(XsdError::Storage)?;
    second.try_copy().map_err(XsdError::Storage)
}

/// Cast a calendar value while admitting every copied exact seconds owner.
/// # Errors
/// Preserves value-space refusal and physical storage refusal separately.
pub fn cast_calendar_admitted(
    source: &XsdValue,
    target: XsdDatatype,
    admit: &mut impl FnMut(
        crate::exact::cost::NumericOperationLayout,
    ) -> Result<(), crate::bigint::LimbScratchError>,
) -> Result<Option<XsdValue>, XsdError> {
    if !target.is_calendar() {
        return Ok(None);
    }
    if source.datatype() == target {
        return Ok(Some(match source {
            XsdValue::DateTime(value) => XsdValue::DateTime(DateTime {
                year: value.year,
                month: value.month,
                day: value.day,
                hour: value.hour,
                minute: value.minute,
                second: copy_exact_seconds_admitted(&value.second, admit)?,
                tz: value.tz,
            }),
            XsdValue::Time(value) => XsdValue::Time(Time {
                hour: value.hour,
                minute: value.minute,
                second: copy_exact_seconds_admitted(&value.second, admit)?,
                tz: value.tz,
            }),
            _ => source.clone(),
        }));
    }
    let (year, month, day, tz) = match source {
        XsdValue::DateTime(value) => {
            if target == XsdDatatype::DateTimeStamp {
                if value.tz.is_none() {
                    return Ok(None);
                }
                return Ok(Some(XsdValue::DateTime(DateTime {
                    year: value.year,
                    month: value.month,
                    day: value.day,
                    hour: value.hour,
                    minute: value.minute,
                    second: copy_exact_seconds_admitted(&value.second, admit)?,
                    tz: value.tz,
                })));
            }
            if target == XsdDatatype::Time {
                return Ok(Some(XsdValue::Time(Time {
                    hour: value.hour % 24,
                    minute: value.minute,
                    second: copy_exact_seconds_admitted(&value.second, admit)?,
                    tz: value.tz,
                })));
            }
            let (year, month, day) = value.civil_date();
            (year, month, day, value.tz)
        }
        XsdValue::Date(value) => {
            if matches!(target, XsdDatatype::DateTime | XsdDatatype::DateTimeStamp) {
                if target == XsdDatatype::DateTimeStamp && value.tz.is_none() {
                    return Ok(None);
                }
                return Ok(Some(XsdValue::DateTime(DateTime {
                    year: value.year,
                    month: value.month,
                    day: value.day,
                    hour: 0,
                    minute: 0,
                    second: Decimal::from_parts(0, 0),
                    tz: value.tz,
                })));
            }
            (i128::from(value.year), value.month, value.day, value.tz)
        }
        _ => return Ok(None),
    };
    let narrow_year = || {
        i64::try_from(year)
            .map_err(|_| arith_overflow(target, "end-of-day calendar cast year overflow"))
    };
    if target == XsdDatatype::Date {
        return Ok(Some(XsdValue::Date(Date {
            year: narrow_year()?,
            month,
            day,
            tz,
        })));
    }
    let (year, month, day) = match target {
        XsdDatatype::GYearMonth => (Some(narrow_year()?), Some(month), None),
        XsdDatatype::GYear => (Some(narrow_year()?), None, None),
        XsdDatatype::GMonthDay => (None, Some(month), Some(day)),
        XsdDatatype::GDay => (None, None, Some(day)),
        XsdDatatype::GMonth => (None, Some(month), None),
        _ => return Ok(None),
    };
    Ok(Some(XsdValue::Gregorian(Gregorian {
        year,
        month,
        day,
        tz,
        datatype: target,
    })))
}

/// Retag a duration subtype while admitting any copied exact seconds owner.
/// # Errors
/// Returns value-shape refusal or physical storage refusal separately.
pub fn cast_duration_admitted(
    source: &Duration,
    target: XsdDatatype,
    admit: &mut impl FnMut(
        crate::exact::cost::NumericOperationLayout,
    ) -> Result<(), crate::bigint::LimbScratchError>,
) -> Result<Option<Duration>, XsdError> {
    let (months, seconds) = match target {
        XsdDatatype::Duration => (
            source.months,
            copy_exact_seconds_admitted(&source.seconds, admit)?,
        ),
        XsdDatatype::YearMonthDuration => (source.months, Decimal::from_parts(0, 0)),
        XsdDatatype::DayTimeDuration => (0, copy_exact_seconds_admitted(&source.seconds, admit)?),
        _ => return Ok(None),
    };
    Duration::new(months, seconds, target).map(Some)
}

/// Construct a duration from a borrowed exact-seconds carrier under the
/// caller's physical admission. The source owner remains live during the copy.
/// # Errors
/// Returns the original value-space or physical storage error.
pub fn duration_from_seconds_admitted(
    months: i64,
    seconds: &Decimal,
    datatype: XsdDatatype,
    admit: &mut impl FnMut(
        crate::exact::cost::NumericOperationLayout,
    ) -> Result<(), crate::bigint::LimbScratchError>,
) -> Result<Duration, XsdError> {
    let seconds = copy_exact_seconds_admitted(seconds, admit)?;
    Duration::new(months, seconds, datatype)
}

// ── Proleptic Gregorian calendar (Howard Hinnant's algorithm) ────────────────────

/// Days since 1970-01-01 for a proleptic-Gregorian civil date — TRULY valid for any
/// `i64` year, including negative, in every build profile. `m` in 1..=12, `d` in
/// 1..=31.
///
/// Computed entirely in `i128`: at the extremes of the `i64` year domain,
/// `era * 146_097` reaches roughly `3.4e21` in magnitude, which overflows `i64`
/// (max `~9.2e18`) but is comfortably inside `i128::MAX` (`~1.7e38`) — over sixteen
/// orders of magnitude of headroom, so no `i128` operation in this function is
/// reachably close to its own overflow boundary and none of them are `checked_*`.
/// An `i64` computation would wrap in a release build (and panic under overflow
/// checks) for well-formed large-year input reachable from the public arithmetic
/// surface, e.g. `"<huge-year>-01-01"^^xsd:date + "P1D"`
/// (`op:add-dayTimeDuration-to-date`).
///
/// Callers that need an `i64` (to populate a `DateTime`/`Date`/`Gregorian` field)
/// narrow the *final* day-count arithmetic with a checked conversion at the point
/// where it is actually used, so a result that is truly out of `i64` range is a
/// typed `OutOfRange` error, never a silent wrap or a panic.
#[must_use]
pub const fn days_from_civil(y: i64, m: u8, d: u8) -> i128 {
    // Widening casts: `From` is not callable in a `const fn`.
    days_from_civil_wide(y as i128, m, d)
}

// The normalized date-time value space can carry one day beyond the last
// lexical `i64` year, so this same day-count law also accepts that year.
const fn days_from_civil_wide(y: i128, m: u8, d: u8) -> i128 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = (if y >= 0 { y } else { y - 399 }) / 400;
    let yoe = y - era * 400; // [0, 399]
    let m = m as i128;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d as i128 - 1; // [0,365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    era * 146_097 + doe - 719_468
}

/// Howard Hinnant's `civil_from_days`: the inverse of [`days_from_civil`]. `days` is
/// the day count relative to 1970-01-01 (may be negative), given — and computed —
/// in `i128` for the identical overflow-safety reason [`days_from_civil`]'s doc
/// spells out (the two functions are inverses of each other and share the same
/// `era * 146_097`-shaped arithmetic, so they share the same hazard and the same
/// fix). Shared by [`datetime_from_unix_seconds`] and the duration/timezone
/// arithmetic below, which all need to turn an exact day count back into a
/// proleptic-Gregorian date.
///
/// The returned year is `i128` too, deliberately not narrowed here: narrowing is
/// the caller's job, at the point where an `i64` field is actually populated, so
/// that a genuinely out-of-`i64`-range result surfaces as a typed `OutOfRange`
/// there instead of this shared primitive having to guess which callers can afford
/// to fail and which cannot.
///
/// Algorithm reference: <https://howardhinnant.github.io/date_algorithms.html>
#[must_use]
pub const fn civil_from_days(days: i128) -> (i128, u8, u8) {
    let z = days + 719_468;
    let era = (if z >= 0 { z } else { z - 146_096 }) / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u8;
    let m = if mp < 10 {
        (mp + 3) as u8
    } else {
        (mp - 9) as u8
    };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d)
}

/// Convert Unix epoch seconds (UTC) to an xsd:dateTime value using Howard Hinnant's
/// civil-from-days algorithm. Pure math — no clock access, wasm-safe.
/// The result always carries timezone offset 0 (UTC / "Z").
pub fn datetime_from_unix_seconds(secs: i64) -> DateTime {
    const SECS_PER_DAY_I64: i64 = 86_400;
    // Split into day offset + time-of-day.
    let days = if secs >= 0 {
        secs / SECS_PER_DAY_I64
    } else {
        (secs - SECS_PER_DAY_I64 + 1) / SECS_PER_DAY_I64
    };
    let tod = secs - days * SECS_PER_DAY_I64; // 0 .. 86399

    let (y, m, d) = civil_from_days(i128::from(days));
    // `days` is bounded by `i64::MIN/86_400 ..= i64::MAX/86_400` (roughly
    // ±1.07e14), so the resulting year is bounded by roughly ±(400 * 1.07e14 /
    // 146_097) — many orders of magnitude inside `i64`. This narrowing cannot
    // fail for any `i64` `secs`, unlike the general case `civil_from_days`
    // documents (see its doc) — it is safe specifically because this function's
    // input is seconds, not an arbitrary duration-shifted year.
    let y = i64::try_from(y)
        .expect("civil_from_days(i128::from(i64 seconds / 86_400)) always fits i64");

    let hour = (tod / 3600) as u8;
    let minute = ((tod % 3600) / 60) as u8;
    let second_whole = i128::from(tod % 60);
    let second = Decimal::from_parts(second_whole, 0);

    DateTime {
        year: y,
        month: m,
        day: d,
        hour,
        minute,
        second,
        tz: Some(0),
    }
}

/// Return the Unix epoch (1970-01-01T00:00:00Z) as an xsd:dateTime value.
/// Useful as the compile-time-safe "now" fallback for `wasm32` targets.
pub fn datetime_epoch() -> DateTime {
    datetime_from_unix_seconds(0)
}

// ── Parsing ──────────────────────────────────────────────────────────────────────

/// Temporal lexical/value-space classification with physical numeric refusal
/// kept separate. Inline seconds do not allocate; wide exact seconds may.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TemporalReadError {
    /// The lexical form does not satisfy its datatype grammar.
    Invalid {
        /// Datatype whose lexical rules were applied.
        datatype: XsdDatatype,
        /// Stable native diagnostic reason.
        reason: &'static str,
    },
    /// A valid lexical exceeds the native value representation.
    OutOfRange {
        /// Datatype whose range was exceeded.
        datatype: XsdDatatype,
        /// Stable native diagnostic reason.
        reason: &'static str,
    },
    /// An inline value constructor refuses its component invariant.
    ConstructorRange {
        /// Datatype whose constructor range was exceeded.
        datatype: XsdDatatype,
        /// Stable native diagnostic reason.
        reason: &'static str,
    },
    /// Native exact-second storage refused independently of lexical validity.
    Storage(crate::bigint::LimbScratchError),
}

impl thin_rust_error::StructuredError for TemporalReadError {
    thin_rust_error::error_visit! {
        Invalid { datatype, reason } => "temporal-invalid" {
            "datatype" => Identifier(datatype.iri()), "reason" => Text(reason),
        },
        OutOfRange { datatype, reason } => "temporal-out-of-range" {
            "datatype" => Identifier(datatype.iri()), "reason" => Text(reason),
        },
        ConstructorRange { datatype, reason } => "temporal-constructor-range" {
            "datatype" => Identifier(datatype.iri()), "reason" => Text(reason),
        },
        Storage(error) => "temporal-storage" { "cause" => Cause(error) },
    }
}

impl TemporalReadError {
    /// The existing F&O error classification without constructing owned text.
    #[must_use]
    pub fn code(self) -> Option<crate::ErrorCode> {
        match self {
            Self::Invalid { .. } => Some(crate::ErrorCode::Forg0001),
            Self::OutOfRange { datatype, reason } | Self::ConstructorRange { datatype, reason } => {
                crate::value::reason::classify(datatype, reason)
            }
            Self::Storage(_) => None,
        }
    }
    fn invalid(datatype: XsdDatatype, _lexical: &str, reason: &'static str) -> Self {
        Self::Invalid { datatype, reason }
    }

    fn from_constructor(error: XsdError) -> Self {
        // Duration's constructor has only OutOfRange failures with empty text.
        // Its String::new() owns no heap allocation, even on refusal.
        match error {
            XsdError::OutOfRange {
                datatype,
                lexical,
                reason,
            } => {
                assert!(
                    lexical.is_empty(),
                    "duration constructor has no lexical input"
                );
                Self::ConstructorRange { datatype, reason }
            }
            _ => unreachable!("duration constructor returns only a range error"),
        }
    }

    /// Materialize the resident API's existing diagnostic only at its boundary.
    #[must_use]
    pub fn into_owned(self, lexical: &str) -> XsdError {
        match self {
            Self::Invalid { datatype, reason } => XsdError::invalid(datatype, lexical, reason),
            Self::OutOfRange { datatype, reason } => XsdError::OutOfRange {
                datatype,
                lexical: lexical.to_owned(),
                reason,
            },
            Self::ConstructorRange { datatype, reason } => XsdError::OutOfRange {
                datatype,
                lexical: String::new(),
                reason,
            },
            Self::Storage(error) => XsdError::Storage(error),
        }
    }
}

/// Parse a supported temporal datatype without owned error text. Wide exact
/// seconds may retain native heap storage in the returned value.
/// None means this datatype belongs to another native parser.
///
/// # Errors
/// The inner result retains lexical versus native range refusal classification.
pub fn read_temporal(
    lexical: &str,
    datatype: XsdDatatype,
) -> Option<Result<XsdValue, TemporalReadError>> {
    read_temporal_mode(lexical, datatype, true)
}

/// Validate the full temporal lexical/value-space shape without constructing
/// unbounded seconds. A governed caller can refuse the numeric layout before
/// invoking the value-producing reader.
pub(crate) fn preflight_temporal(
    lexical: &str,
    datatype: XsdDatatype,
) -> Option<Result<(), TemporalReadError>> {
    read_temporal_mode(lexical, datatype, false).map(|result| result.map(|_| ()))
}

/// Checked peak native bytes for exact temporal seconds after a successful
/// allocation-free preflight. This includes parse conversion, all retained
/// component coefficients, weighted D/H/M products and sums, scale alignment,
/// normalization, and the resulting coefficient. Summing phase peaks is
/// deliberately conservative: it admits all allocations before any are made.
pub(crate) fn temporal_parse_bytes(
    lexical: &str,
    datatype: XsdDatatype,
) -> Result<usize, crate::bigint::LimbScratchError> {
    use crate::bigint::LimbScratchError::SizeOverflow;
    use crate::exact::cost::{self, IntegerOperation};
    let plan =
        |text: &str, kind| cost::numeric_parse_layout(text, kind, false)?.ok_or(SizeOverflow);
    let add = |a: usize, b: usize| a.checked_add(b).ok_or(SizeOverflow);
    let clock_seconds = |text: &str| -> Result<usize, crate::bigint::LimbScratchError> {
        let second = text.rsplit_once(':').ok_or(SizeOverflow)?.1;
        Ok(plan(second, XsdDatatype::Decimal)?.required_bytes())
    };
    match datatype {
        XsdDatatype::DateTime | XsdDatatype::DateTimeStamp => {
            let time = lexical.split_once('T').ok_or(SizeOverflow)?.1;
            let (body, _) = split_tz(datatype, lexical, time).map_err(|_| SizeOverflow)?;
            clock_seconds(body)
        }
        XsdDatatype::Time => {
            let (body, _) = split_tz(datatype, lexical, lexical).map_err(|_| SizeOverflow)?;
            clock_seconds(body)
        }
        XsdDatatype::Duration | XsdDatatype::DayTimeDuration | XsdDatatype::YearMonthDuration => {
            let body = lexical.strip_prefix('-').unwrap_or(lexical);
            let body = body.strip_prefix('P').ok_or(SizeOverflow)?;
            let (date, time) = body
                .split_once('T')
                .map_or((body, ""), |(date, time)| (date, time));
            let [_, _, days] =
                duration_fields(datatype, lexical, date, *b"YMD").map_err(|_| SizeOverflow)?;
            let [hours, minutes, seconds] =
                duration_fields(datatype, lexical, time, *b"HMS").map_err(|_| SizeOverflow)?;
            let components = [days, hours, minutes];
            let mut peak = 0_usize;
            let mut input_limbs = [0_u64; 3];
            let mut largest_digits = 0_u64;
            for (index, text) in components.into_iter().enumerate() {
                if let Some(text) = text {
                    let layout = plan(text, XsdDatatype::Integer)?;
                    peak = add(peak, layout.required_bytes())?;
                    let digits = u64::try_from(text.trim_start_matches('0').len())
                        .map_err(|_| SizeOverflow)?;
                    largest_digits = largest_digits.max(digits);
                    input_limbs[index] = cost::limbs_for_digits(digits);
                }
            }
            let seconds_text = seconds.unwrap_or("0");
            let seconds_layout = plan(seconds_text, XsdDatatype::Decimal)?;
            peak = add(peak, seconds_layout.required_bytes())?;
            let seconds_digits = cost::decimal_coefficient_digits(seconds_text)?;
            let seconds_limbs =
                cost::limbs_for_digits(u64::try_from(seconds_digits).map_err(|_| SizeOverflow)?);
            if largest_digits == 0 && seconds_limbs <= 3 {
                return Ok(peak);
            }
            let mut weighted_limbs = [0_u64; 3];
            for (weighted, limbs) in weighted_limbs.iter_mut().zip(input_limbs) {
                *weighted = if limbs == 0 {
                    0
                } else {
                    limbs.checked_add(1).ok_or(SizeOverflow)?
                };
            }
            for limbs in input_limbs {
                let layout = cost::integer_operation_layout(
                    limbs,
                    1,
                    false,
                    false,
                    IntegerOperation::Multiply,
                )?;
                peak = add(peak, layout.required_bytes())?;
            }
            let first_sum = cost::integer_operation_layout(
                weighted_limbs[0],
                weighted_limbs[1],
                false,
                false,
                IntegerOperation::Add,
            )?;
            peak = add(peak, first_sum.required_bytes())?;
            let whole_limbs = weighted_limbs[0]
                .max(weighted_limbs[1])
                .max(weighted_limbs[2])
                .checked_add(2)
                .ok_or(SizeOverflow)?;
            let second_sum = cost::integer_operation_layout(
                whole_limbs,
                weighted_limbs[2],
                false,
                false,
                IntegerOperation::Add,
            )?;
            peak = add(peak, second_sum.required_bytes())?;
            let fraction_scale = seconds_text
                .split_once('.')
                .map_or(0, |(_, fraction)| fraction.trim_end_matches('0').len());
            let scale = u64::try_from(fraction_scale).map_err(|_| SizeOverflow)?;
            let power_limbs = cost::limbs_for_digits(scale)
                .checked_add(1)
                .ok_or(SizeOverflow)?;
            let aligned_whole_limbs = whole_limbs
                .checked_add(power_limbs)
                .and_then(|limbs| limbs.checked_add(2))
                .ok_or(SizeOverflow)?;
            // The seconds coefficient may dominate the aligned D/H/M whole:
            // P1DT<wide-integer>S keeps that coefficient and the reconstructed
            // sum live at once, including normalization and a possible sign
            // copy for negative durations.
            let result_limbs = aligned_whole_limbs
                .max(seconds_limbs)
                .checked_add(1)
                .ok_or(SizeOverflow)?;
            // Alignment owns a power-of-ten construction (two power buffers),
            // shifted whole coefficient, second coefficient, sum destination,
            // and native normalization's proven extra words. A negative result
            // can also own one negated coefficient while the positive dies.
            let alignment_words = power_limbs
                .checked_mul(2)
                .and_then(|words| words.checked_add(result_limbs.checked_mul(4)?))
                .and_then(|words| {
                    words.checked_add(cost::normalization_extra_words(result_limbs).ok()?)
                })
                .ok_or(SizeOverflow)?;
            let alignment_bytes = usize::try_from(alignment_words)
                .map_err(|_| SizeOverflow)?
                .checked_mul(size_of::<u64>())
                .ok_or(SizeOverflow)?;
            add(peak, alignment_bytes)
        }
        _ => Ok(0),
    }
}

fn read_temporal_mode(
    lexical: &str,
    datatype: XsdDatatype,
    read_exact: bool,
) -> Option<Result<XsdValue, TemporalReadError>> {
    use XsdDatatype as D;
    Some(match datatype {
        D::DateTime | D::DateTimeStamp => {
            read_datetime_as(datatype, lexical, read_exact).map(XsdValue::DateTime)
        }
        D::Date => read_date(lexical).map(XsdValue::Date),
        D::Time => read_time(lexical, read_exact).map(XsdValue::Time),
        D::Duration | D::DayTimeDuration | D::YearMonthDuration => {
            read_duration(datatype, lexical, read_exact).map(XsdValue::Duration)
        }
        D::GYear | D::GMonth | D::GDay | D::GYearMonth | D::GMonthDay => {
            read_gregorian(datatype, lexical).map(XsdValue::Gregorian)
        }
        _ => return None,
    })
}

/// The seconds field of a `dateTime` or `time` lexical form, exactly as written:
/// `"2023-12-25T10:30:05.500"` is `05.500`, `"10:30:00.250Z"` is `00.250`. This is
/// what SPARQL `SECONDS` returns ("the seconds part of the lexical form of arg"),
/// so a trailing zero of the fraction and a leading zero of the field survive,
/// which the parsed value no longer records. `None` when `lexical` is not shaped
/// like a time of day (no `hh:mm:ss` tail once a timezone is split off); the
/// caller has already parsed `lexical`, so for a valid form the field is the text
/// after its last `:`.
#[must_use]
pub fn seconds_field_text(lexical: &str) -> Option<&str> {
    let (body, _) = split_tz(XsdDatatype::DateTime, lexical, lexical).ok()?;
    let (_, field) = body.rsplit_once(':')?;
    crate::numeric::is_decimal_lexical(field).then_some(field)
}

/// Parse the existing resident dateTime surface.
pub fn parse_datetime(lexical: &str) -> Result<DateTime, XsdError> {
    read_datetime_as(XsdDatatype::DateTime, lexical, true)
        .map_err(|error| error.into_owned(lexical))
}
/// Parse dateTimeStamp through the same reader, requiring an explicit timezone.
pub fn parse_datetime_stamp(lexical: &str) -> Result<DateTime, XsdError> {
    read_datetime_as(XsdDatatype::DateTimeStamp, lexical, true)
        .map_err(|error| error.into_owned(lexical))
}
/// Parse the existing resident date surface.
pub fn parse_date(lexical: &str) -> Result<Date, XsdError> {
    read_date(lexical).map_err(|error| error.into_owned(lexical))
}
/// Parse the existing resident time surface.
pub fn parse_time(lexical: &str) -> Result<Time, XsdError> {
    read_time(lexical, true).map_err(|error| error.into_owned(lexical))
}
/// Parse the existing resident duration surface.
pub fn parse_duration(datatype: XsdDatatype, lexical: &str) -> Result<Duration, XsdError> {
    read_duration(datatype, lexical, true).map_err(|error| error.into_owned(lexical))
}
/// Parse the existing resident Gregorian surface.
pub fn parse_gregorian(datatype: XsdDatatype, lexical: &str) -> Result<Gregorian, XsdError> {
    read_gregorian(datatype, lexical).map_err(|error| error.into_owned(lexical))
}

/// Split a trailing timezone (`Z`, `+hh:mm`, `-hh:mm`) off the time portion. Returns
/// `(body_without_tz, tz_minutes_option)`.
fn split_tz<'a>(
    dt: XsdDatatype,
    lexical: &str,
    s: &'a str,
) -> Result<(&'a str, Option<i32>), TemporalReadError> {
    if let Some(body) = s.strip_suffix('Z') {
        return Ok((body, Some(0)));
    }
    // A tz sign is the last '+' or '-' AND must look like "±hh:mm" (len 6). The
    // split is checked, so an offset inside a multi-byte character is no
    // timezone and the body's own parse refuses the lexical. Past that split,
    // the ASCII sign and ':' make every field slice below a char boundary.
    if let Some((body, tail)) = s.len().checked_sub(6).and_then(|at| s.split_at_checked(at)) {
        let sign = tail.as_bytes()[0];
        if (sign == b'+' || sign == b'-') && tail.as_bytes()[3] == b':' {
            // `i32::from_str` also takes a sign, so "+-1:00" would read an hour
            // of -1: both fields are exactly two ASCII digits.
            if !all_ascii_digits(&tail[1..3]) || !all_ascii_digits(&tail[4..6]) {
                return Err(TemporalReadError::invalid(
                    dt,
                    lexical,
                    "timezone fields must be two digits",
                ));
            }
            let hh: i32 = tail[1..3]
                .parse()
                .map_err(|_| TemporalReadError::invalid(dt, lexical, "bad timezone hour"))?;
            let mm: i32 = tail[4..6]
                .parse()
                .map_err(|_| TemporalReadError::invalid(dt, lexical, "bad timezone minute"))?;
            if hh > 14 || mm > 59 {
                return Err(TemporalReadError::invalid(
                    dt,
                    lexical,
                    "timezone out of range",
                ));
            }
            let mut off = hh * 60 + mm;
            if sign == b'-' {
                off = -off;
            }
            if off.abs() > MAX_TZ_MIN {
                return Err(TemporalReadError::invalid(
                    dt,
                    lexical,
                    "timezone exceeds ±14:00",
                ));
            }
            return Ok((body, Some(off)));
        }
    }
    Ok((s, None))
}

/// Whether `text` is non-empty and all ASCII digits.
fn all_ascii_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

/// A lexically valid numeral (`digits`, every byte an ASCII digit) read into a
/// native integer. A numeral too wide for `T` is still in the lexical space —
/// XSD's years and duration fields are unbounded — so that failure is
/// [`TemporalReadError::OutOfRange`], never [`TemporalReadError::Invalid`].
fn parse_numeral<T: std::str::FromStr>(
    dt: XsdDatatype,
    _lexical: &str,
    digits: &str,
    reason: &'static str,
) -> Result<T, TemporalReadError> {
    debug_assert!(all_ascii_digits(digits), "{digits:?} is a numeral");
    digits.parse().map_err(|_| TemporalReadError::OutOfRange {
        datatype: dt,
        reason,
    })
}

/// A field that is in the lexical space but whose value may lie beyond this
/// crate's representable range. Its [`TemporalReadError::OutOfRange`] is held until the
/// rest of the lexical form has been checked, so a malformed lexical is never
/// reported as merely out of range.
type Deferred<T> = Result<T, TemporalReadError>;

/// A seconds field reported against temporal datatype `dt`. Malformed text is
/// [`TemporalReadError::Invalid`]; an exact decimal preserves every fractional
/// digit, while a physical parsing refusal remains a deferred typed error.
fn parse_seconds(
    dt: XsdDatatype,
    lexical: &str,
    text: &str,
    read_exact: bool,
) -> Result<Deferred<Decimal>, TemporalReadError> {
    if !crate::numeric::is_decimal_lexical(text) {
        return Err(TemporalReadError::invalid(dt, lexical, "bad seconds"));
    }
    if !read_exact {
        if let Some((_, fraction)) = text.split_once('.') {
            u32::try_from(fraction.len()).map_err(|_| TemporalReadError::OutOfRange {
                datatype: dt,
                reason: "seconds decimal scale exceeds u32",
            })?;
        }
        return Ok(Ok(Decimal::from_parts(0, 0)));
    }
    Ok(
        Decimal::try_from_lexical(text).map_err(|error| match error {
            crate::exact::ExactParseError::Storage(error) => TemporalReadError::Storage(error),
            crate::exact::ExactParseError::ScaleOverflow => TemporalReadError::OutOfRange {
                datatype: dt,
                reason: "seconds decimal scale exceeds u32",
            },
            crate::exact::ExactParseError::InvalidLexical { .. } => {
                TemporalReadError::invalid(dt, lexical, "bad seconds")
            }
        }),
    )
}

/// A year numeral (`digits`, four or more ASCII digits, negated when `neg`): its
/// value, deferred when it does not fit `i64`, and a year with the same leap-ness
/// for the calendar checks — 400 divides 10 000, so the last four digits decide it.
fn read_year(dt: XsdDatatype, lexical: &str, neg: bool, digits: &str) -> (Deferred<i64>, i64) {
    let sign = |magnitude: i64| if neg { -magnitude } else { magnitude };
    let value = parse_numeral::<i64>(dt, lexical, digits, "year beyond i64").map(sign);
    let calendar_year = value.as_ref().map_or_else(
        |_| {
            sign(
                digits[digits.len().saturating_sub(4)..]
                    .parse()
                    .unwrap_or(0),
            )
        },
        |year| *year,
    );
    (value, calendar_year)
}

/// Whether `year` is a leap year of the proleptic Gregorian calendar: divisible
/// by 4, except centuries unless also divisible by 400 (XSD 1.1 Part 2
/// Appendix D.3, whose calendar every date grammar in the workspace uses).
/// Negative years follow the same rule; year 0 (1 BCE) is a leap year.
#[must_use]
pub const fn is_leap(year: i64) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

/// Number of days in a given month for a proleptic-Gregorian year.
/// Uses the signed year directly; negative years follow the same leap-year rule as
/// positive ones ([`is_leap`]). A `month` outside 1..=12 answers `0`, which no
/// day number satisfies, so a caller range-checking a day against it refuses.
#[must_use]
pub const fn days_in_month(year: i64, month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap(year) => 29,
        2 => 28,
        _ => 0, // invalid month — caught by caller before reaching here
    }
}

/// Parse `[-]YYYY[Y...]-MM-DD` into `(year, month, day)`, the year deferred.
fn parse_ymd(
    dt: XsdDatatype,
    lexical: &str,
    s: &str,
) -> Result<(Deferred<i64>, u8, u8), TemporalReadError> {
    let neg = s.starts_with('-');
    let body = if neg { &s[1..] } else { s };
    let Some((year_text, month_day)) = body.split_once('-') else {
        return Err(TemporalReadError::invalid(
            dt,
            lexical,
            "expected YYYY-MM-DD",
        ));
    };
    let Some((month_text, day_text)) = month_day.split_once('-') else {
        return Err(TemporalReadError::invalid(
            dt,
            lexical,
            "expected YYYY-MM-DD",
        ));
    };
    if day_text.contains('-') {
        return Err(TemporalReadError::invalid(
            dt,
            lexical,
            "expected YYYY-MM-DD",
        ));
    }
    if year_text.len() < 4 || month_text.len() != 2 || day_text.len() != 2 {
        return Err(TemporalReadError::invalid(
            dt,
            lexical,
            "bad date field widths",
        ));
    }
    // `from_str` also takes a leading `+`, which no date field carries.
    if !all_ascii_digits(year_text) || !all_ascii_digits(month_text) || !all_ascii_digits(day_text)
    {
        return Err(TemporalReadError::invalid(
            dt,
            lexical,
            "date fields must be ASCII digits",
        ));
    }
    // XSD 1.1 §3.3.7: a year wider than 4 digits must not have a leading zero.
    // Exactly 4 digits with a leading zero (e.g. "0044", "0000") are valid.
    if year_text.len() > 4 && year_text.starts_with('0') {
        return Err(TemporalReadError::invalid(
            dt,
            lexical,
            "year wider than 4 digits must not have a leading zero",
        ));
    }
    let (year, calendar_year) = read_year(dt, lexical, neg, year_text);
    let month: u8 = month_text
        .parse()
        .map_err(|_| TemporalReadError::invalid(dt, lexical, "bad month"))?;
    let day: u8 = day_text
        .parse()
        .map_err(|_| TemporalReadError::invalid(dt, lexical, "bad day"))?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return Err(TemporalReadError::invalid(
            dt,
            lexical,
            "month/day out of range",
        ));
    }
    if day > days_in_month(calendar_year, month) {
        return Err(TemporalReadError::invalid(
            dt,
            lexical,
            "day out of range for month",
        ));
    }
    Ok((year, month, day))
}

/// Parse `hh:mm:ss(.fff)?` into `(hour, minute, second)`, the second deferred.
fn parse_hms(
    dt: XsdDatatype,
    lexical: &str,
    s: &str,
    read_exact: bool,
) -> Result<(u8, u8, Deferred<Decimal>), TemporalReadError> {
    let Some((hour_text, minute_second)) = s.split_once(':') else {
        return Err(TemporalReadError::invalid(dt, lexical, "expected hh:mm:ss"));
    };
    let Some((minute_text, second_text)) = minute_second.split_once(':') else {
        return Err(TemporalReadError::invalid(dt, lexical, "expected hh:mm:ss"));
    };
    if second_text.contains(':') {
        return Err(TemporalReadError::invalid(dt, lexical, "expected hh:mm:ss"));
    }
    if hour_text.len() != 2 || minute_text.len() != 2 {
        return Err(TemporalReadError::invalid(
            dt,
            lexical,
            "bad time field widths",
        ));
    }
    // `from_str` also takes a leading `+`; the seconds field is two digits and
    // an optional fraction (`ss(.s+)?`), never `5` or `005`.
    let (whole_seconds, _) = second_text.split_once('.').unwrap_or((second_text, ""));
    if !all_ascii_digits(hour_text)
        || !all_ascii_digits(minute_text)
        || whole_seconds.len() != 2
        || !all_ascii_digits(whole_seconds)
    {
        return Err(TemporalReadError::invalid(
            dt,
            lexical,
            "time fields must be two ASCII digits",
        ));
    }
    let hour: u8 = hour_text
        .parse()
        .map_err(|_| TemporalReadError::invalid(dt, lexical, "bad hour"))?;
    let minute: u8 = minute_text
        .parse()
        .map_err(|_| TemporalReadError::invalid(dt, lexical, "bad minute"))?;
    // Reject a trailing-dot seconds lexical (e.g. "00.") — parse_decimal accepts it
    // as a valid decimal ("1.0") but it is not a valid XSD time seconds field.
    if second_text.ends_with('.') {
        return Err(TemporalReadError::invalid(
            dt,
            lexical,
            "seconds has trailing decimal point",
        ));
    }
    // Reject a leading sign in the seconds field — seconds must be non-negative.
    if second_text.starts_with('-') || second_text.starts_with('+') {
        return Err(TemporalReadError::invalid(
            dt,
            lexical,
            "seconds must not have a sign",
        ));
    }
    // Complete the clock grammar and bounds before constructing exact seconds,
    // so a malformed later field never triggers numeric storage first.
    if whole_seconds >= "60" {
        return Err(TemporalReadError::invalid(
            dt,
            lexical,
            "seconds out of range (must be < 60)",
        ));
    }
    if minute > 59 {
        return Err(TemporalReadError::invalid(
            dt,
            lexical,
            "minute out of range",
        ));
    }
    if hour > 24 {
        return Err(TemporalReadError::invalid(dt, lexical, "hour out of range"));
    }
    // Hour 24 is only valid as exactly 24:00:00 (end-of-day sentinel).
    if hour == 24
        && (minute != 0
            || second_text
                .bytes()
                .any(|byte| byte.is_ascii_digit() && byte != b'0'))
    {
        return Err(TemporalReadError::invalid(
            dt,
            lexical,
            "hour 24 is only valid as 24:00:00",
        ));
    }
    let second = parse_seconds(dt, lexical, second_text, read_exact)?;
    Ok((hour, minute, second))
}

/// `xsd:dateTime` = `date 'T' time tz?`.
fn read_datetime_as(
    dt: XsdDatatype,
    s: &str,
    read_exact: bool,
) -> Result<DateTime, TemporalReadError> {
    let (date_part, time_part) = s
        .split_once('T')
        .ok_or_else(|| TemporalReadError::invalid(dt, s, "missing 'T'"))?;
    let (time_no_tz, tz) = split_tz(dt, s, time_part)?;
    if dt == XsdDatatype::DateTimeStamp && tz.is_none() {
        return Err(TemporalReadError::invalid(
            dt,
            s,
            "dateTimeStamp requires a timezone",
        ));
    }
    let (year, month, day) = parse_ymd(dt, s, date_part)?;
    let (hour, minute, second) = parse_hms(dt, s, time_no_tz, read_exact)?;
    let (year, second) = (year?, second?);
    Ok(DateTime {
        year,
        month,
        day,
        hour,
        minute,
        second,
        tz,
    })
}

/// `xsd:date` = `date tz?`.
fn read_date(s: &str) -> Result<Date, TemporalReadError> {
    let dt = XsdDatatype::Date;
    let (body, tz) = split_tz(dt, s, s)?;
    let (year, month, day) = parse_ymd(dt, s, body)?;
    let year = year?;
    Ok(Date {
        year,
        month,
        day,
        tz,
    })
}

/// `xsd:time` = `time tz?`.
fn read_time(s: &str, read_exact: bool) -> Result<Time, TemporalReadError> {
    let dt = XsdDatatype::Time;
    let (body, tz) = split_tz(dt, s, s)?;
    let (hour, minute, second) = parse_hms(dt, s, body, read_exact)?;
    let second = second?;
    Ok(Time {
        // XSD time has no date: its end-of-day lexical maps to the same
        // midnight value as 00:00:00, unlike dateTime's next-day sentinel.
        hour: hour % 24,
        minute,
        second,
        tz,
    })
}

/// The numerals of one half of a duration lexical — the date part with
/// `designators` `Y`, `M`, `D` or the time part with `H`, `M`, `S` — indexed by
/// designator. Each designator follows a non-empty numeral and comes at most once,
/// in order; only the last (`S`) takes a fraction (`n.`, `.n` and `n.n` all read,
/// as `duSecondFrag` allows), which [`parse_seconds`] then validates. Anything else
/// is refused.
fn duration_fields<'a>(
    dt: XsdDatatype,
    lexical: &str,
    part: &'a str,
    designators: [u8; 3],
) -> Result<[Option<&'a str>; 3], TemporalReadError> {
    let mut fields = [None; 3];
    let mut next = 0;
    let mut rest = part;
    while !rest.is_empty() {
        let fraction_allowed = designators.get(next..).is_some_and(|d| d.contains(&b'S'));
        let width = rest
            .bytes()
            .take_while(|byte| byte.is_ascii_digit() || (fraction_allowed && *byte == b'.'))
            .count();
        let (numeral, tail) = rest.split_at(width);
        let Some(&designator) = tail.as_bytes().first() else {
            return Err(TemporalReadError::invalid(
                dt,
                lexical,
                "duration numeral without a designator",
            ));
        };
        let Some(index) = designators
            .iter()
            .skip(next)
            .position(|&d| d == designator)
            .map(|offset| next + offset)
        else {
            return Err(TemporalReadError::invalid(
                dt,
                lexical,
                "duration designator out of order, repeated or unknown",
            ));
        };
        if numeral.is_empty() || (numeral.contains('.') && designators[index] != b'S') {
            return Err(TemporalReadError::invalid(
                dt,
                lexical,
                "duration designator without a valid numeral",
            ));
        }
        fields[index] = Some(numeral);
        next = index + 1;
        // The designator is ASCII, so this is a char boundary.
        rest = &tail[1..];
    }
    Ok(fields)
}

/// `xsd:duration` and subtypes: `[-]PnYnMnDTnHnMnS` (any component group optional,
/// at least one present; the `T` separates date from time components).
fn read_duration(
    dt: XsdDatatype,
    s: &str,
    read_exact: bool,
) -> Result<Duration, TemporalReadError> {
    let neg = s.starts_with('-');
    let body = s.strip_prefix('-').unwrap_or(s);
    let body = body
        .strip_prefix('P')
        .ok_or_else(|| TemporalReadError::invalid(dt, s, "duration must start with 'P'"))?;
    let (date_part, time_part) = match body.split_once('T') {
        Some((d, t)) => (d, Some(t)),
        None => (body, None),
    };

    // XSD 1.1 Part 2 pattern facets on the two named subtypes (§3.4.26–§3.4.27):
    // `yearMonthDuration` is `[^DT]*` — no day component and no time part at all;
    // `dayTimeDuration` is `[^YM]*(T.*)?` — no year/month component in the date
    // part (an `M` inside the *time* part denotes minutes and is unrestricted).
    // `xsd:duration` itself carries no pattern facet and accepts every component.
    match dt {
        XsdDatatype::YearMonthDuration if date_part.contains('D') || time_part.is_some() => {
            return Err(TemporalReadError::invalid(
                dt,
                s,
                "yearMonthDuration must not have a day or time component",
            ));
        }
        XsdDatatype::DayTimeDuration if date_part.contains('Y') || date_part.contains('M') => {
            return Err(TemporalReadError::invalid(
                dt,
                s,
                "dayTimeDuration must not have a year or month component",
            ));
        }
        _ => {}
    }

    // The lexical grammar first (XSD 1.1 Part 2 §3.3.6.2, `durationLexicalRep`):
    // each designator at most once and in order, every designator after a
    // numeral, a fraction only on the seconds, at least one field, and a `T`
    // only before a time field. Only then are the numerals read as values, so a
    // numeral too wide for its field is out of range, never ill-formed.
    let [years, months_field, days] = duration_fields(dt, s, date_part, *b"YMD")?;
    let [hours, minutes, secs] = match time_part {
        Some(time_part) => {
            let fields = duration_fields(dt, s, time_part, *b"HMS")?;
            if fields.iter().all(Option::is_none) {
                return Err(TemporalReadError::invalid(
                    dt,
                    s,
                    "'T' must be followed by a time component",
                ));
            }
            fields
        }
        None => [None; 3],
    };
    if years.is_none() && months_field.is_none() && days.is_none() && time_part.is_none() {
        return Err(TemporalReadError::invalid(
            dt,
            s,
            "duration has no components",
        ));
    }
    let sec_decimal = secs
        .map(|text| parse_seconds(dt, s, text, read_exact))
        .transpose()?;

    let numeral = |text: Option<&str>| -> Result<i64, TemporalReadError> {
        text.map_or(Ok(0), |digits| {
            parse_numeral(dt, s, digits, "duration field beyond i64")
        })
    };
    let months_overflow = || TemporalReadError::OutOfRange {
        datatype: dt,
        reason: "duration months overflow",
    };
    let (years, months_field) = (numeral(years)?, numeral(months_field)?);
    let mut months = years
        .checked_mul(12)
        .and_then(|from_years| from_years.checked_add(months_field))
        .ok_or_else(months_overflow)?;
    let exact_numeral = |text: Option<&str>| -> Result<Integer, TemporalReadError> {
        if !read_exact {
            return Ok(Integer::ZERO);
        }
        text.map_or(Ok(Integer::ZERO), |digits| {
            Integer::try_from_lexical(digits).map_err(|error| match error {
                crate::exact::ExactParseError::Storage(error) => TemporalReadError::Storage(error),
                crate::exact::ExactParseError::InvalidLexical { .. }
                | crate::exact::ExactParseError::ScaleOverflow => {
                    TemporalReadError::invalid(dt, s, "bad duration numeral")
                }
            })
        })
    };
    let days = exact_numeral(days)?;
    let hours = exact_numeral(hours)?;
    let minutes = exact_numeral(minutes)?;
    let day_seconds = days
        .try_mul(&Integer::from_i128(SECS_PER_DAY))
        .map_err(TemporalReadError::Storage)?;
    let hour_seconds = hours
        .try_mul(&Integer::from_i128(3600))
        .map_err(TemporalReadError::Storage)?;
    let minute_seconds = minutes
        .try_mul(&Integer::from_i128(60))
        .map_err(TemporalReadError::Storage)?;
    let with_hours = day_seconds
        .try_add(&hour_seconds)
        .map_err(TemporalReadError::Storage)?;
    let seconds = with_hours
        .try_add(&minute_seconds)
        .map_err(TemporalReadError::Storage)?;
    let base_seconds = Decimal::from_integer(seconds);
    let mut total_secs = if let Some(decimal) = sec_decimal {
        base_seconds
            .try_add_fallible(&decimal?)
            .map_err(TemporalReadError::Storage)?
    } else {
        base_seconds
    };
    if neg {
        months = months.checked_neg().ok_or(TemporalReadError::OutOfRange {
            datatype: dt,
            reason: "duration months overflow",
        })?;
        total_secs = total_secs.try_neg().map_err(TemporalReadError::Storage)?;
    }
    Duration::new(months, total_secs, dt).map_err(TemporalReadError::from_constructor)
}

// ── Gregorian family parsing ─────────────────────────────────────────────────────

/// Parse a year part `[-]YYYY[Y...]` (no trailing components).
/// Returns `(signed_year, remaining_str_after_year_digits)`, the year deferred.
/// The year must be ≥4 digits; >4 digits must not have a leading zero.
fn parse_year_str<'a>(
    dt: XsdDatatype,
    lexical: &str,
    s: &'a str,
) -> Result<(Deferred<i64>, &'a str), TemporalReadError> {
    let neg = s.starts_with('-');
    let digits_start = usize::from(neg);
    let rest = &s[digits_start..];
    // Find how many leading ASCII digits there are.
    let n_digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if n_digits < 4 {
        return Err(TemporalReadError::invalid(
            dt,
            lexical,
            "year must be at least 4 digits",
        ));
    }
    let year_digits = &rest[..n_digits];
    if n_digits > 4 && year_digits.starts_with('0') {
        return Err(TemporalReadError::invalid(
            dt,
            lexical,
            "year wider than 4 digits must not have a leading zero",
        ));
    }
    let (year, _) = read_year(dt, lexical, neg, year_digits);
    let after = &rest[n_digits..];
    Ok((year, after))
}

/// Max days per month with February = 29 (no year available; allow Feb 29).
/// Index 0 = January, index 11 = December.
const MONTH_MAX_DAYS_LEAP: [u8; 12] = [31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];

/// A two-digit Gregorian field (`MM` or `DD`, XSD 1.1 Part 2 Appendix D): its largest
/// value and the refusals naming it.
struct TwoDigitField {
    /// The field's largest value; the smallest is `1`.
    max: u8,
    /// The refusal of a field that is not exactly two ASCII digits.
    width: &'static str,
    /// The refusal of a field outside `1..=max`.
    range: &'static str,
}

/// `monthFrag ::= ('0' [1-9]) | ('1' [0-2])`.
const MONTH_FIELD: TwoDigitField = TwoDigitField {
    max: 12,
    width: "month must be exactly 2 digits",
    range: "month out of range (01-12)",
};

/// `dayFrag ::= ('0' [1-9]) | ([12] digit) | ('3' [01])`.
const DAY_FIELD: TwoDigitField = TwoDigitField {
    max: 31,
    width: "day must be exactly 2 digits",
    range: "day out of range (01-31)",
};

/// Parse a two-digit Gregorian field, returning its value in `1..=field.max`: the
/// one reading of `MM` and `DD`. Exactly two ASCII digits, so the value is read
/// off the two bytes and no signed or wider spelling can slip through.
fn parse_two_digit_field(
    dt: XsdDatatype,
    lexical: &str,
    s: &str,
    field: &TwoDigitField,
) -> Result<u8, TemporalReadError> {
    let &[tens, units] = s.as_bytes() else {
        return Err(TemporalReadError::invalid(dt, lexical, field.width));
    };
    if !tens.is_ascii_digit() || !units.is_ascii_digit() {
        return Err(TemporalReadError::invalid(dt, lexical, field.width));
    }
    let value = (tens - b'0') * 10 + (units - b'0');
    if !(1..=field.max).contains(&value) {
        return Err(TemporalReadError::invalid(dt, lexical, field.range));
    }
    Ok(value)
}

/// Dispatch parser for all five Gregorian datatypes.
fn read_gregorian(datatype: XsdDatatype, lexical: &str) -> Result<Gregorian, TemporalReadError> {
    let dt = datatype;
    match dt {
        XsdDatatype::GYear => {
            // [-]YYYY[Y...][tz]
            let (body, tz) = split_tz(dt, lexical, lexical)?;
            let (year, after) = parse_year_str(dt, lexical, body)?;
            if !after.is_empty() {
                return Err(TemporalReadError::invalid(
                    dt,
                    lexical,
                    "unexpected content after gYear",
                ));
            }
            Ok(Gregorian {
                year: Some(year?),
                month: None,
                day: None,
                tz,
                datatype: dt,
            })
        }
        XsdDatatype::GMonth => {
            // --MM[tz]
            let (body, tz) = split_tz(dt, lexical, lexical)?;
            let s = body.strip_prefix("--").ok_or_else(|| {
                TemporalReadError::invalid(dt, lexical, "gMonth must start with '--'")
            })?;
            // After stripping "--", s must be exactly "MM" (2 digits)
            if s.len() != 2 {
                return Err(TemporalReadError::invalid(
                    dt,
                    lexical,
                    "gMonth must be '--MM'",
                ));
            }
            let month = parse_two_digit_field(dt, lexical, s, &MONTH_FIELD)?;
            Ok(Gregorian {
                year: None,
                month: Some(month),
                day: None,
                tz,
                datatype: dt,
            })
        }
        XsdDatatype::GDay => {
            // ---DD[tz]
            let (body, tz) = split_tz(dt, lexical, lexical)?;
            let s = body.strip_prefix("---").ok_or_else(|| {
                TemporalReadError::invalid(dt, lexical, "gDay must start with '---'")
            })?;
            if s.len() != 2 {
                return Err(TemporalReadError::invalid(
                    dt,
                    lexical,
                    "gDay must be '---DD'",
                ));
            }
            let day = parse_two_digit_field(dt, lexical, s, &DAY_FIELD)?;
            Ok(Gregorian {
                year: None,
                month: None,
                day: Some(day),
                tz,
                datatype: dt,
            })
        }
        XsdDatatype::GYearMonth => {
            // [-]YYYY[Y...]-MM[tz]
            let (body, tz) = split_tz(dt, lexical, lexical)?;
            let (year, after) = parse_year_str(dt, lexical, body)?;
            // after must be "-MM"
            let mm_str = after.strip_prefix('-').ok_or_else(|| {
                TemporalReadError::invalid(dt, lexical, "gYearMonth: expected '-MM' after year")
            })?;
            if mm_str.len() != 2 {
                return Err(TemporalReadError::invalid(
                    dt,
                    lexical,
                    "gYearMonth: month part must be 2 digits",
                ));
            }
            let month = parse_two_digit_field(dt, lexical, mm_str, &MONTH_FIELD)?;
            Ok(Gregorian {
                year: Some(year?),
                month: Some(month),
                day: None,
                tz,
                datatype: dt,
            })
        }
        XsdDatatype::GMonthDay => {
            // --MM-DD[tz]
            let (body, tz) = split_tz(dt, lexical, lexical)?;
            let s = body.strip_prefix("--").ok_or_else(|| {
                TemporalReadError::invalid(dt, lexical, "gMonthDay must start with '--'")
            })?;
            // s must be "MM-DD" — exactly 5 chars
            if s.len() != 5 || s.as_bytes()[2] != b'-' {
                return Err(TemporalReadError::invalid(
                    dt,
                    lexical,
                    "gMonthDay must be '--MM-DD'",
                ));
            }
            let month = parse_two_digit_field(dt, lexical, &s[..2], &MONTH_FIELD)?;
            let day = parse_two_digit_field(dt, lexical, &s[3..5], &DAY_FIELD)?;
            // Validate day against month; use leap reference (Feb max = 29).
            let max_day = MONTH_MAX_DAYS_LEAP[(month - 1) as usize];
            if day > max_day {
                return Err(TemporalReadError::invalid(
                    dt,
                    lexical,
                    "day out of range for month",
                ));
            }
            Ok(Gregorian {
                year: None,
                month: Some(month),
                day: Some(day),
                tz,
                datatype: dt,
            })
        }
        _ => Err(TemporalReadError::invalid(
            dt,
            lexical,
            "not a Gregorian datatype",
        )),
    }
}

// ── Comparison (XSD partial order) ───────────────────────────────────────────────

/// The naive whole-seconds offset (timezone NOT applied) on the proleptic timeline.
/// `days` is `i128` (matching [`days_from_civil`]) so a comparison — unlike
/// arithmetic that must build a concrete `i64`-typed calendar value — never has to
/// narrow at all, and so can never fail for any `i64` year on either side.
fn naive_secs(days: i128, hour: u8, minute: u8, sec_whole: i128) -> i128 {
    days * SECS_PER_DAY + i128::from(hour) * 3600 + i128::from(minute) * 60 + sec_whole
}

/// Compare two minute bases plus validated seconds in `[0, 60)`. If the bases
/// differ, their difference is at least a minute and cannot be reversed by
/// either seconds field; only equal bases need native decimal comparison.
fn cmp_point_admitted(
    a_base: i128,
    a_second: &Decimal,
    b_base: i128,
    b_second: &Decimal,
    admit: &mut impl FnMut(
        crate::exact::cost::NumericOperationLayout,
    ) -> Result<(), crate::bigint::LimbScratchError>,
) -> Result<Ordering, crate::bigint::LimbScratchError> {
    match a_base.cmp(&b_base) {
        Ordering::Equal => Decimal::try_cmp_parts_admitted(
            a_second.unscaled(),
            a_second.scale(),
            b_second.unscaled(),
            b_second.scale(),
            admit,
        ),
        order => Ok(order),
    }
}

/// The XSD partial-order comparison for a timezoned point: naive whole seconds +
/// fractional seconds + optional timezone (minutes). `None` = indeterminate.
fn cmp_timeline_admitted(
    a_naive: i128,
    a_second: &Decimal,
    a_tz: Option<i32>,
    b_naive: i128,
    b_second: &Decimal,
    b_tz: Option<i32>,
    admit: &mut impl FnMut(
        crate::exact::cost::NumericOperationLayout,
    ) -> Result<(), crate::bigint::LimbScratchError>,
) -> Result<Option<Ordering>, crate::bigint::LimbScratchError> {
    match (a_tz, b_tz) {
        (Some(ta), Some(tb)) => cmp_point_admitted(
            a_naive - i128::from(ta) * 60,
            a_second,
            b_naive - i128::from(tb) * 60,
            b_second,
            admit,
        )
        .map(Some),
        (None, None) => cmp_point_admitted(a_naive, a_second, b_naive, b_second, admit).map(Some),
        (None, Some(tb)) => {
            let b_utc = b_naive - i128::from(tb) * 60;
            // a's UTC instant lies in [a_naive - 14h, a_naive + 14h].
            if cmp_point_admitted(a_naive + TZ_BOUND_SECS, a_second, b_utc, b_second, admit)?
                == Ordering::Less
            {
                Ok(Some(Ordering::Less))
            } else if cmp_point_admitted(a_naive - TZ_BOUND_SECS, a_second, b_utc, b_second, admit)?
                == Ordering::Greater
            {
                Ok(Some(Ordering::Greater))
            } else {
                Ok(None)
            }
        }
        (Some(_), None) => {
            cmp_timeline_admitted(b_naive, b_second, b_tz, a_naive, a_second, a_tz, admit)
                .map(|order| order.map(Ordering::reverse))
        }
    }
}

/// Compare two `dateTime` values (XSD partial order).
#[must_use]
pub fn cmp_datetime(a: &DateTime, b: &DateTime) -> Option<Ordering> {
    cmp_datetime_admitted(a, b, &mut |_| Ok(())).expect("resident datetime comparison allocation")
}

/// Compare dateTimes with checked native seconds admission.
/// # Errors
/// Returns physical refusal before scale-alignment scratch is allocated.
pub fn cmp_datetime_admitted(
    a: &DateTime,
    b: &DateTime,
    admit: &mut impl FnMut(
        crate::exact::cost::NumericOperationLayout,
    ) -> Result<(), crate::bigint::LimbScratchError>,
) -> Result<Option<Ordering>, crate::bigint::LimbScratchError> {
    let an = naive_secs(days_from_civil(a.year, a.month, a.day), a.hour, a.minute, 0);
    let bn = naive_secs(days_from_civil(b.year, b.month, b.day), b.hour, b.minute, 0);
    cmp_timeline_admitted(an, &a.second, a.tz, bn, &b.second, b.tz, admit)
}

/// Compare two `date` values (XSD partial order; midnight on the proleptic timeline).
#[must_use]
pub fn cmp_date(a: &Date, b: &Date) -> Option<Ordering> {
    cmp_date_admitted(a, b, &mut |_| Ok(())).expect("resident date comparison allocation")
}

/// Compare dates with the same admitted timeline owner as dateTimes.
/// # Errors
/// Returns physical refusal if native seconds comparison needs storage.
pub fn cmp_date_admitted(
    a: &Date,
    b: &Date,
    admit: &mut impl FnMut(
        crate::exact::cost::NumericOperationLayout,
    ) -> Result<(), crate::bigint::LimbScratchError>,
) -> Result<Option<Ordering>, crate::bigint::LimbScratchError> {
    let zero = Decimal::from_parts(0, 0);
    let an = naive_secs(days_from_civil(a.year, a.month, a.day), 0, 0, 0);
    let bn = naive_secs(days_from_civil(b.year, b.month, b.day), 0, 0, 0);
    cmp_timeline_admitted(an, &zero, a.tz, bn, &zero, b.tz, admit)
}

/// Compare two `time` values (XSD partial order; within a single notional day).
#[must_use]
pub fn cmp_time(a: &Time, b: &Time) -> Option<Ordering> {
    cmp_time_admitted(a, b, &mut |_| Ok(())).expect("resident time comparison allocation")
}

/// Compare times with checked native seconds admission.
/// # Errors
/// Returns physical refusal before scale-alignment scratch is allocated.
pub fn cmp_time_admitted(
    a: &Time,
    b: &Time,
    admit: &mut impl FnMut(
        crate::exact::cost::NumericOperationLayout,
    ) -> Result<(), crate::bigint::LimbScratchError>,
) -> Result<Option<Ordering>, crate::bigint::LimbScratchError> {
    let an = naive_secs(0, a.hour, a.minute, 0);
    let bn = naive_secs(0, b.hour, b.minute, 0);
    cmp_timeline_admitted(an, &a.second, a.tz, bn, &b.second, b.tz, admit)
}

/// Compare two `duration` values: a two-component partial order over (months,
/// seconds). Agreement on both components gives the order; disagreement is
/// indeterminate (`None`). Totally-ordered subtypes (`dayTimeDuration` with
/// months = 0, `yearMonthDuration` with seconds = 0) always resolve.
///
/// ## Chosen `=` semantics for cross-subtype pairs
///
/// The value space is the pair `(months, seconds)` regardless of which lexical
/// subtype the duration was parsed as. Cross-subtype pairs with zero in the
/// "other" component are therefore **comparable** at the value level:
/// - `"P0M"^^yearMonthDuration` has `(months=0, seconds=0)`.
/// - `"PT0S"^^dayTimeDuration` has `(months=0, seconds=0)`.
///
/// Both reduce to the zero pair → `cmp_duration` returns `Some(Equal)`.
///
/// Non-zero cross-subtype pairs (e.g. `"P1Y"` vs `"P1D"`) disagree on at least
/// one component → `None` (genuinely incomparable per XSD §3.6.5).
///
/// ## Why `<`/`>` is indeterminate but `=` is total (see [`duration_equal`])
///
/// This function and [`duration_equal`] answer two genuinely different questions
/// over the same (months, seconds) pair, and the difference is not an oversight:
///
/// - XPath F&O defines `lt`/`gt` on durations **only for the two named
///   subtypes** (`dayTimeDuration`, `yearMonthDuration`), each of which is
///   totally ordered on its own. Comparing across incommensurable months/seconds
///   — `"P1M"` vs `"P30D"` — has no defined order, so this function's `None` is a
///   **spec-mandated outcome**, exactly like every other `None` this crate
///   returns from a `cmp_*` function (see the crate-level docs).
/// - XPath F&O's `op:duration-equal`, by contrast, is defined over the general
///   `xs:duration` and is **total**: it compares months and seconds
///   componentwise and always returns a boolean, never an error, even for
///   incommensurable pairs. `"P1M" = "P30D"` is `false`, not indeterminate.
///
/// So `cmp_duration(a, b) == Some(Ordering::Equal)` and `duration_equal(a, b)`
/// always agree (equality is the one relation both functions define the same
/// way), but a `None` from this function does **not** imply `duration_equal`
/// also has nothing to say — `duration_equal` always has an answer.
#[must_use]
pub fn cmp_duration(a: &Duration, b: &Duration) -> Option<Ordering> {
    cmp_duration_admitted(a, b, &mut |_| Ok(())).expect("resident duration comparison allocation")
}

/// Compare duration components under the caller's native numeric admission.
/// # Errors
/// Returns physical refusal before seconds alignment allocates.
pub fn cmp_duration_admitted(
    a: &Duration,
    b: &Duration,
    admit: &mut impl FnMut(
        crate::exact::cost::NumericOperationLayout,
    ) -> Result<(), crate::bigint::LimbScratchError>,
) -> Result<Option<Ordering>, crate::bigint::LimbScratchError> {
    let m = a.months.cmp(&b.months);
    let s = Decimal::try_cmp_parts_admitted(
        a.seconds.unscaled(),
        a.seconds.scale(),
        b.seconds.unscaled(),
        b.seconds.scale(),
        admit,
    )?;
    Ok(match (m, s) {
        (Ordering::Equal, Ordering::Equal) => Some(Ordering::Equal),
        (Ordering::Equal, o) | (o, Ordering::Equal) => Some(o),
        (a, b) if a == b => Some(a),
        _ => None,
    })
}

/// `xs:duration` value-space equality (XPath F&O `op:duration-equal`) — **total**,
/// unlike [`cmp_duration`]'s partial order. See that function's doc comment for
/// the full explanation of why `=` and `<`/`>` genuinely differ here.
///
/// Componentwise on `(months, seconds)`, with **no datatype-tag gate**:
/// `op:duration-equal`'s parameter type is the general `xs:duration`, so
/// cross-subtype pairs (e.g. a `yearMonthDuration` against a `dayTimeDuration`)
/// are in scope and compare by value, exactly like [`cmp_duration`]'s zero-pair
/// case. `"P1M" = "P30D"` is `false` — never an error.
///
/// Seconds equality compares exact coefficient/scale pairs through
/// [`Decimal::try_cmp_parts_admitted`]. Coefficient 10 at scale 1 and coefficient
/// 1 at scale 0 denote the same value; their stored representations differ.
///
/// # Examples
///
/// ```rust
/// use purrdf_xsd::{XsdDatatype, parse, value_cmp, value_equal};
///
/// let p1m = parse("P1M", XsdDatatype::YearMonthDuration)?;
/// let p30d = parse("P30D", XsdDatatype::DayTimeDuration)?;
///
/// // Total: always an answer, never an error.
/// assert_eq!(value_equal(&p1m, &p30d), Some(false));
/// // Partial: incommensurable components have no defined order.
/// assert_eq!(value_cmp(&p1m, &p30d), None);
/// # Ok::<(), purrdf_xsd::XsdError>(())
/// ```
#[must_use]
pub fn duration_equal(a: &Duration, b: &Duration) -> bool {
    duration_equal_admitted(a, b, &mut |_| Ok(())).expect("resident duration equality allocation")
}

/// Value-space duration equality with admitted seconds comparison.
/// # Errors
/// Returns physical refusal before native scale-alignment scratch is allocated.
pub fn duration_equal_admitted(
    a: &Duration,
    b: &Duration,
    admit: &mut impl FnMut(
        crate::exact::cost::NumericOperationLayout,
    ) -> Result<(), crate::bigint::LimbScratchError>,
) -> Result<bool, crate::bigint::LimbScratchError> {
    if a.months != b.months {
        return Ok(false);
    }
    Decimal::try_cmp_parts_admitted(
        a.seconds.unscaled(),
        a.seconds.scale(),
        b.seconds.unscaled(),
        b.seconds.scale(),
        admit,
    )
    .map(Ordering::is_eq)
}

/// Compare two Gregorian values (XSD partial order).
///
/// Different Gregorian types are **incomparable** (`None`): comparing a `gYear` to a
/// `gMonth` is a SPARQL type error, not a numeric comparison.
///
/// For values of the same type, absent fields are filled with reference defaults
/// anchored to 2000-01-01 — a **leap** year chosen so that `--02-29` comparisons are
/// well-defined. The reference: year=2000, month=1, day=1.  Using a leap year for the
/// reference ensures `--02-29` maps to a valid calendar date and thus participates in
/// the timeline correctly.
///
/// The resulting naive-second offset is then fed into `cmp_timeline` with the values'
/// timezone offsets, giving XSD's tz-indeterminate partial order for free.
#[must_use]
pub fn cmp_gregorian(a: &Gregorian, b: &Gregorian) -> Option<Ordering> {
    if a.datatype != b.datatype {
        return None;
    }
    let zero = Decimal::from_parts(0, 0);
    // Reference: year 2000 (leap), month 1, day 1.
    const REF_YEAR: i64 = 2000;
    const REF_MONTH: u8 = 1;
    const REF_DAY: u8 = 1;

    let ay = a.year.unwrap_or(REF_YEAR);
    let am = a.month.unwrap_or(REF_MONTH);
    let ad = a.day.unwrap_or(REF_DAY);

    let by = b.year.unwrap_or(REF_YEAR);
    let bm = b.month.unwrap_or(REF_MONTH);
    let bd = b.day.unwrap_or(REF_DAY);

    let an = naive_secs(days_from_civil(ay, am, ad), 0, 0, 0);
    let bn = naive_secs(days_from_civil(by, bm, bd), 0, 0, 0);
    cmp_timeline_admitted(an, &zero, a.tz, bn, &zero, b.tz, &mut |_| Ok(()))
        .expect("resident Gregorian comparison allocation")
}

// ── Shared exact-arithmetic helpers ───────────────────────────────────────────────

/// Build an `OutOfRange` error for an arithmetic overflow with no offending lexical
/// (the operands are values, not lexicals, at this layer).
fn arith_overflow(datatype: XsdDatatype, reason: &'static str) -> XsdError {
    XsdError::OutOfRange {
        datatype,
        lexical: String::new(),
        reason,
    }
}

fn divide_decimal_exact(dividend: &Decimal, divisor: &Decimal) -> Result<Decimal, XsdError> {
    dividend
        .try_div_fallible(divisor, crate::exact::DivisionPolicy::xsd_default())
        .map_err(|error| match error {
            crate::exact::ExactOperationError::Value(crate::exact::ExactError::DivisionByZero) => {
                XsdError::DivisionByZero {
                    datatype: XsdDatatype::Decimal,
                }
            }
            crate::exact::ExactOperationError::Value(other) => XsdError::Exact(other),
            crate::exact::ExactOperationError::Storage(error) => XsdError::Storage(error),
        })
}

/// Add a `months_delta` to a (year, month) pair, per proleptic-Gregorian month
/// arithmetic (no day component — the caller clamps the day separately, XML Schema
/// Appendix E). Exact; errors only on genuine `i64` year overflow.
fn shift_year_month(
    datatype: XsdDatatype,
    year: i64,
    month: u8,
    months_delta: i64,
) -> Result<(i64, u8), XsdError> {
    let total = i128::from(year)
        .checked_mul(12)
        .and_then(|v| v.checked_add(i128::from(month) - 1))
        .and_then(|v| v.checked_add(i128::from(months_delta)))
        .ok_or_else(|| arith_overflow(datatype, "year-month arithmetic overflow"))?;
    let new_year = total.div_euclid(12);
    let new_month = (total.rem_euclid(12) + 1) as u8;
    // The lexical year domain is symmetric — `parse_ymd`/`parse_year_str` parse a
    // sign-free magnitude into `i64`, so a lexical year ranges over
    // `-i64::MAX..=i64::MAX`. `i64::MIN` (whose magnitude has no positive `i64`
    // counterpart) is therefore not a representable year and must not be let
    // through by arithmetic either.
    let new_year = i64::try_from(new_year)
        .ok()
        .filter(|y| *y != i64::MIN)
        .ok_or_else(|| arith_overflow(datatype, "year overflow"))?;
    Ok((new_year, new_month))
}

/// A calendar date/time's naive local fields, grouped into one value so the
/// arithmetic helpers below stay within clippy's `too_many_arguments` budget.
struct CalendarPoint {
    year: i64,
    month: u8,
    day: u8,
    hour: u8,
    minute: u8,
    second: Decimal,
}

impl CalendarPoint {
    /// A date at midnight (for date-only arithmetic, whose time-of-day fields are
    /// discarded by the caller after [`add_seconds_decimal`] returns).
    fn midnight(year: i64, month: u8, day: u8) -> Self {
        Self {
            year,
            month,
            day,
            hour: 0,
            minute: 0,
            second: Decimal::from_parts(0, 0),
        }
    }

    /// A time-of-day paired with an arbitrary reference date (for time-only
    /// arithmetic, whose date fields are discarded by the caller).
    fn on_reference_date(hour: u8, minute: u8, second: Decimal) -> Self {
        Self {
            year: 2000,
            month: 1,
            day: 1,
            hour,
            minute,
            second,
        }
    }
}

/// Split an exact second count into an Euclidean day offset and a nonnegative
/// remainder strictly below one day, even when the value is negative.
fn split_seconds_day_admitted(
    value: &Decimal,
    admit: &mut impl FnMut(
        crate::exact::cost::NumericOperationLayout,
    ) -> Result<(), crate::bigint::LimbScratchError>,
) -> Result<(Integer, Decimal), XsdError> {
    use crate::bigint::LimbScratchError::SizeOverflow;
    use crate::exact::cost::IntegerOperation;
    let whole = value
        .try_to_integer_truncated_admitted(admit)
        .map_err(XsdError::Storage)?;
    let whole_live =
        usize::try_from(whole.heap_bytes()).map_err(|_| XsdError::Storage(SizeOverflow))?;
    let fraction = Decimal::try_sub_parts_admitted(
        value.unscaled(),
        value.scale(),
        &whole,
        0,
        &mut |layout| admit(layout.with_live(whole_live)?),
    )
    .map_err(XsdError::Storage)?;
    let day = Integer::from_i128(SECS_PER_DAY);
    let fraction_live =
        usize::try_from(fraction.heap_bytes()).map_err(|_| XsdError::Storage(SizeOverflow))?;
    let live = whole_live
        .checked_add(fraction_live)
        .ok_or(XsdError::Storage(SizeOverflow))?;
    let (mut days, mut remainder) = whole
        .try_div_rem_admitted(&day, &mut |layout| admit(layout.with_live(live)?))
        .map_err(|error| match error {
            crate::exact::ExactOperationError::Value(error) => XsdError::Exact(error),
            crate::exact::ExactOperationError::Storage(error) => XsdError::Storage(error),
        })?;
    drop(whole);
    if remainder.is_negative() || (remainder.is_zero() && fraction.is_negative()) {
        let live = crate::exact::cost::live_integer_bytes(&[&days, &remainder])
            .map_err(XsdError::Storage)?
            .checked_add(fraction_live)
            .ok_or(XsdError::Storage(SizeOverflow))?;
        admit(
            days.operation_layout(&Integer::ONE, IntegerOperation::Subtract)
                .and_then(|layout| layout.with_live(live))
                .map_err(XsdError::Storage)?,
        )
        .map_err(XsdError::Storage)?;
        days = days.try_sub(&Integer::ONE).map_err(XsdError::Storage)?;
        let live = crate::exact::cost::live_integer_bytes(&[&days, &remainder])
            .map_err(XsdError::Storage)?
            .checked_add(fraction_live)
            .ok_or(XsdError::Storage(SizeOverflow))?;
        admit(
            remainder
                .operation_layout(&day, IntegerOperation::Add)
                .and_then(|layout| layout.with_live(live))
                .map_err(XsdError::Storage)?,
        )
        .map_err(XsdError::Storage)?;
        remainder = remainder.try_add(&day).map_err(XsdError::Storage)?;
    }
    let days_live =
        usize::try_from(days.heap_bytes()).map_err(|_| XsdError::Storage(SizeOverflow))?;
    let remainder_live =
        usize::try_from(remainder.heap_bytes()).map_err(|_| XsdError::Storage(SizeOverflow))?;
    let live = days_live
        .checked_add(remainder_live)
        .and_then(|sum| sum.checked_add(fraction_live))
        .ok_or(XsdError::Storage(SizeOverflow))?;
    let remainder = Decimal::from_integer(remainder)
        .try_add_admitted(&fraction, &mut |layout| admit(layout.with_live(live)?))
        .map_err(XsdError::Storage)?;
    Ok((days, remainder))
}

/// Add an exact seconds-shaped `delta` (a `Decimal`, e.g. a `dayTimeDuration`'s
/// seconds component, or a whole-minute timezone shift) to a calendar date/time,
/// returning the resulting `(year, month, day, hour, minute, second)`. The delta may
/// be negative and of any magnitude; only the resulting calendar year is bounded;
/// day/month/year all roll over correctly. Exact — no float rounding, and no panics:
/// exact intermediate arithmetic preserves every fractional digit.
fn add_seconds_decimal_admitted(
    datatype: XsdDatatype,
    point: &CalendarPoint,
    delta: &Decimal,
    admit: &mut impl FnMut(
        crate::exact::cost::NumericOperationLayout,
    ) -> Result<(), crate::bigint::LimbScratchError>,
) -> Result<(i64, u8, u8, u8, u8, Decimal), XsdError> {
    use crate::bigint::LimbScratchError::SizeOverflow;
    let base_secs = i128::from(point.hour) * 3600 + i128::from(point.minute) * 60;
    let base = Decimal::from_integer(Integer::from_i128(base_secs));
    let with_second = base
        .try_add_admitted(&point.second, admit)
        .map_err(XsdError::Storage)?;
    let with_second_live =
        usize::try_from(with_second.heap_bytes()).map_err(|_| XsdError::Storage(SizeOverflow))?;
    let total = with_second
        .try_add_admitted(delta, &mut |layout| {
            admit(layout.with_live(with_second_live)?)
        })
        .map_err(XsdError::Storage)?;
    drop(with_second);
    let total_live =
        usize::try_from(total.heap_bytes()).map_err(|_| XsdError::Storage(SizeOverflow))?;
    let (day_delta, remainder) =
        split_seconds_day_admitted(&total, &mut |layout| admit(layout.with_live(total_live)?))?;
    drop(total);
    let day_live =
        usize::try_from(day_delta.heap_bytes()).map_err(|_| XsdError::Storage(SizeOverflow))?;
    let remainder_live =
        usize::try_from(remainder.heap_bytes()).map_err(|_| XsdError::Storage(SizeOverflow))?;
    let live = day_live
        .checked_add(remainder_live)
        .ok_or(XsdError::Storage(SizeOverflow))?;
    let tod_secs = remainder
        .try_to_integer_truncated_admitted(&mut |layout| admit(layout.with_live(live)?))
        .map_err(XsdError::Storage)?
        .to_i128()
        .expect("Euclidean remainder is less than one day");
    let hour_new = (tod_secs / 3600) as u8;
    let minute_new = ((tod_secs % 3600) / 60) as u8;
    let minute_base = Decimal::from_integer(Integer::from_i128(
        i128::from(hour_new) * 3600 + i128::from(minute_new) * 60,
    ));
    let second_new = remainder
        .try_sub_admitted(&minute_base, &mut |layout| admit(layout.with_live(live)?))
        .map_err(XsdError::Storage)?;

    // A Time result discards the reference date. Its seconds may contain an
    // arbitrarily large whole-day offset, which cannot affect the time-of-day.
    if datatype == XsdDatatype::Time {
        return Ok((
            point.year,
            point.month,
            point.day,
            hour_new,
            minute_new,
            second_new,
        ));
    }
    let day_delta = day_delta
        .to_i128()
        .map_err(|_| arith_overflow(datatype, "datetime arithmetic overflow"))?;

    // `days_from_civil` and `civil_from_days` are `i128`-internal and cannot
    // overflow for any `i64` year (see their docs) — this is exactly the F2
    // regression's reachable case: `year` here can be an astronomically large
    // `i64` (e.g. from a prior `yearMonthDuration` shift, or straight from a
    // wide-lexical `xsd:date`/`xsd:dateTime` literal), and the day-count math
    // below must not wrap or panic for it. Only the FINAL result — an actual
    // `i64` calendar year — is narrowed, with a typed `OutOfRange` if it
    // genuinely does not fit.
    let base_days = days_from_civil(point.year, point.month, point.day);
    let total_days = base_days
        .checked_add(day_delta)
        .ok_or_else(|| arith_overflow(datatype, "datetime arithmetic overflow"))?;
    let (y, m, d) = civil_from_days(total_days);
    // Same lexical-year-domain fact as `shift_year_month`: the lexical space is
    // symmetric (`-i64::MAX..=i64::MAX`), so `i64::MIN` is not a representable
    // year and this narrowing must reject it, not just genuine `i64` overflow.
    let y = i64::try_from(y)
        .ok()
        .filter(|y| *y != i64::MIN)
        .ok_or_else(|| arith_overflow(datatype, "date overflow"))?;

    Ok((y, m, d, hour_new, minute_new, second_new))
}

/// One side of an [`instant_diff`] subtraction: days-since-epoch, time-of-day, and
/// timezone. `days` is `i128` (matching [`days_from_civil`]'s return), so
/// constructing an `Instant` from a wide-year `DateTime`/`Date` can never overflow.
struct Instant<'a> {
    days: i128,
    hour: u8,
    minute: u8,
    second: &'a Decimal,
    tz: Option<i32>,
}

/// The exact instant difference `a - b` as a `dayTimeDuration` `Duration`. Mirrors
/// the XSD partial order's tz-indeterminacy rule (see [`cmp_timeline`]): mixing a
/// timezoned and an untimezoned operand has no well-defined instant difference, so —
/// rather than guessing an implicit timezone this crate has no execution context to
/// supply — that case is a hard `Indeterminate`, not a best-effort answer.
/// Both-timezoned and both-untimezoned pairs are always determinate.
fn instant_diff_admitted(
    _datatype: XsdDatatype,
    a: &Instant<'_>,
    b: &Instant<'_>,
    admit: &mut impl FnMut(
        crate::exact::cost::NumericOperationLayout,
    ) -> Result<(), crate::bigint::LimbScratchError>,
) -> Result<Duration, XsdError> {
    if a.tz.is_some() != b.tz.is_some() {
        return Err(XsdError::Indeterminate {
            reason: "subtract: indeterminate timezone mix (one operand has a timezone, the other does not)",
        });
    }
    let a_tz_secs = i128::from(a.tz.unwrap_or(0)) * 60;
    let b_tz_secs = i128::from(b.tz.unwrap_or(0)) * 60;
    let a_naive =
        a.days * SECS_PER_DAY + i128::from(a.hour) * 3600 + i128::from(a.minute) * 60 - a_tz_secs;
    let b_naive =
        b.days * SECS_PER_DAY + i128::from(b.hour) * 3600 + i128::from(b.minute) * 60 - b_tz_secs;
    let a_base = Decimal::from_integer(Integer::from_i128(a_naive));
    let b_base = Decimal::from_integer(Integer::from_i128(b_naive));
    use crate::bigint::LimbScratchError::SizeOverflow;
    let a_total = a_base
        .try_add_admitted(a.second, admit)
        .map_err(XsdError::Storage)?;
    let a_live =
        usize::try_from(a_total.heap_bytes()).map_err(|_| XsdError::Storage(SizeOverflow))?;
    let b_total = b_base
        .try_add_admitted(b.second, &mut |layout| admit(layout.with_live(a_live)?))
        .map_err(XsdError::Storage)?;
    let b_live =
        usize::try_from(b_total.heap_bytes()).map_err(|_| XsdError::Storage(SizeOverflow))?;
    let live = a_live
        .checked_add(b_live)
        .ok_or(XsdError::Storage(SizeOverflow))?;
    let difference = a_total
        .try_sub_admitted(&b_total, &mut |layout| admit(layout.with_live(live)?))
        .map_err(XsdError::Storage)?;
    Duration::new(0, difference, XsdDatatype::DayTimeDuration)
}

/// Require `dur`'s seconds component to be zero — the value-level condition XSD
/// 1.1 Part 2 §3.4.27's `[^DT]*` pattern facet guarantees for every
/// `yearMonthDuration`. Parse-time facet enforcement makes the declared tag and
/// the value's components coincide for the two named subtypes, so checking the
/// component rather than the tag is a strict relaxation of the old tag-only guard:
/// every `yearMonthDuration` still passes, and the general `xsd:duration` tag now
/// passes too whenever its seconds component happens to be zero.
fn require_year_month_duration(dur: &Duration) -> Result<(), XsdError> {
    if dur.seconds.is_zero() {
        Ok(())
    } else {
        Err(XsdError::TypeMismatch {
            reason: "operation requires a duration with a zero seconds component (yearMonthDuration-shaped)",
        })
    }
}

/// Require `dur`'s months component to be zero — the value-level condition XSD 1.1
/// Part 2 §3.4.26's `[^YM]*(T.*)?` pattern facet guarantees for every
/// `dayTimeDuration`. See [`require_year_month_duration`] for why checking the
/// component rather than the tag is a strict relaxation of the old guard.
fn require_day_time_duration(dur: &Duration) -> Result<(), XsdError> {
    if dur.months == 0 {
        Ok(())
    } else {
        Err(XsdError::TypeMismatch {
            reason: "operation requires a duration with a zero months component (dayTimeDuration-shaped)",
        })
    }
}

// ── Timezone adjustment (XPath F&O §9.6) ──────────────────────────────────────────

/// Validate and normalize an `fn:adjust-*-to-timezone` `$timezone` argument, given in
/// seconds (the natural unit of a `dayTimeDuration`, which is what F&O types this
/// parameter as). `None` means "remove the timezone". A `Some` value must be an exact
/// whole number of minutes with magnitude `<= 14:00`, matching the lexical timezone
/// grammar this crate already enforces in `split_tz`.
fn validate_timezone_seconds(
    datatype: XsdDatatype,
    secs: Option<i64>,
) -> Result<Option<i32>, XsdError> {
    let Some(secs) = secs else {
        return Ok(None);
    };
    if secs % 60 != 0 {
        return Err(XsdError::invalid(
            datatype,
            &secs.to_string(),
            "timezone must be a whole number of minutes",
        ));
    }
    let minutes = secs / 60;
    if minutes.abs() > i64::from(MAX_TZ_MIN) {
        return Err(XsdError::invalid(
            datatype,
            &secs.to_string(),
            "timezone exceeds ±14:00",
        ));
    }
    // SAFETY: |minutes| <= MAX_TZ_MIN (840), well within i32.
    Ok(Some(minutes as i32))
}

/// `fn:adjust-dateTime-to-timezone($input, $timezone)` (XPath F&O §9.6.1). `timezone`
/// is given in seconds (a `dayTimeDuration` magnitude); `None` removes the timezone.
/// If `dt` already has a timezone and `timezone` is `Some`, the local fields are
/// shifted so the result denotes the **same instant**, expressed in the new offset
/// (day/month/year may roll over). If `dt` has no timezone, `timezone` is attached
/// with no shift — the local fields are left as-is.
pub fn adjust_datetime_to_timezone(
    dt: &DateTime,
    timezone: Option<i64>,
) -> Result<DateTime, XsdError> {
    adjust_datetime_to_timezone_admitted(dt, timezone, &mut |_| Ok(()))
}

/// Adjust a dateTime with admitted exact-seconds copies and arithmetic.
/// # Errors
/// Preserves invalid timezone and calendar errors separately from storage refusal.
pub fn adjust_datetime_to_timezone_admitted(
    dt: &DateTime,
    timezone: Option<i64>,
    admit: &mut impl FnMut(
        crate::exact::cost::NumericOperationLayout,
    ) -> Result<(), crate::bigint::LimbScratchError>,
) -> Result<DateTime, XsdError> {
    let new_tz = validate_timezone_seconds(XsdDatatype::DateTime, timezone)?;
    let retagged = |tz, admit: &mut _| {
        Ok(DateTime {
            year: dt.year,
            month: dt.month,
            day: dt.day,
            hour: dt.hour,
            minute: dt.minute,
            second: copy_exact_seconds_admitted(&dt.second, admit)?,
            tz,
        })
    };
    match (dt.tz, new_tz) {
        (_, None) => retagged(None, admit),
        (None, Some(tz)) => retagged(Some(tz), admit),
        (Some(old), Some(new)) => {
            let delta = Decimal::from_parts(i128::from(new - old) * 60, 0);
            let point = CalendarPoint {
                year: dt.year,
                month: dt.month,
                day: dt.day,
                hour: dt.hour,
                minute: dt.minute,
                second: copy_exact_seconds_admitted(&dt.second, admit)?,
            };
            let live = usize::try_from(point.second.heap_bytes())
                .map_err(|_| XsdError::Storage(crate::bigint::LimbScratchError::SizeOverflow))?;
            let (y, m, d, h, mi, s) = add_seconds_decimal_admitted(
                XsdDatatype::DateTime,
                &point,
                &delta,
                &mut |layout| admit(layout.with_live(live)?),
            )?;
            Ok(DateTime {
                year: y,
                month: m,
                day: d,
                hour: h,
                minute: mi,
                second: s,
                tz: Some(new),
            })
        }
    }
}

/// `fn:adjust-date-to-timezone($input, $timezone)` (XPath F&O §9.6.2). Same rule as
/// [`adjust_datetime_to_timezone`], applied to a date: when both sides have a
/// timezone, the date is treated as midnight in its own offset, shifted to the new
/// offset (which may roll the date to the previous or next day), and only the
/// resulting date is kept.
pub fn adjust_date_to_timezone(d: &Date, timezone: Option<i64>) -> Result<Date, XsdError> {
    adjust_date_to_timezone_admitted(d, timezone, &mut |_| Ok(()))
}

/// Adjust a date with admitted calendar arithmetic.
/// # Errors
/// Preserves invalid timezone and calendar errors separately from storage refusal.
pub fn adjust_date_to_timezone_admitted(
    d: &Date,
    timezone: Option<i64>,
    admit: &mut impl FnMut(
        crate::exact::cost::NumericOperationLayout,
    ) -> Result<(), crate::bigint::LimbScratchError>,
) -> Result<Date, XsdError> {
    let new_tz = validate_timezone_seconds(XsdDatatype::Date, timezone)?;
    let retagged = |tz| Date {
        year: d.year,
        month: d.month,
        day: d.day,
        tz,
    };
    match (d.tz, new_tz) {
        (_, None) => Ok(retagged(None)),
        (None, Some(tz)) => Ok(retagged(Some(tz))),
        (Some(old), Some(new)) => {
            let delta = Decimal::from_parts(i128::from(new - old) * 60, 0);
            let point = CalendarPoint::midnight(d.year, d.month, d.day);
            let (y, m, dd, _h, _mi, _s) =
                add_seconds_decimal_admitted(XsdDatatype::Date, &point, &delta, admit)?;
            Ok(Date {
                year: y,
                month: m,
                day: dd,
                tz: Some(new),
            })
        }
    }
}

/// `fn:adjust-time-to-timezone($input, $timezone)` (XPath F&O §9.6.3). Same rule as
/// [`adjust_datetime_to_timezone`], applied to a time: when both sides have a
/// timezone, the time is combined with an arbitrary reference date (F&O's own
/// worked example uses 1972-12-31; the date is discarded afterward, so any valid
/// date gives the same time-of-day result) and shifted; only the resulting
/// time-of-day is kept.
pub fn adjust_time_to_timezone(t: &Time, timezone: Option<i64>) -> Result<Time, XsdError> {
    adjust_time_to_timezone_admitted(t, timezone, &mut |_| Ok(()))
}

/// Adjust a time with admitted exact-seconds copies and arithmetic.
/// # Errors
/// Preserves invalid timezone and calendar errors separately from storage refusal.
pub fn adjust_time_to_timezone_admitted(
    t: &Time,
    timezone: Option<i64>,
    admit: &mut impl FnMut(
        crate::exact::cost::NumericOperationLayout,
    ) -> Result<(), crate::bigint::LimbScratchError>,
) -> Result<Time, XsdError> {
    let new_tz = validate_timezone_seconds(XsdDatatype::Time, timezone)?;
    let retagged = |tz, admit: &mut _| {
        Ok(Time {
            hour: t.hour,
            minute: t.minute,
            second: copy_exact_seconds_admitted(&t.second, admit)?,
            tz,
        })
    };
    match (t.tz, new_tz) {
        (_, None) => retagged(None, admit),
        (None, Some(tz)) => retagged(Some(tz), admit),
        (Some(old), Some(new)) => {
            let delta = Decimal::from_parts(i128::from(new - old) * 60, 0);
            let point = CalendarPoint {
                year: 1972,
                month: 12,
                day: 31,
                hour: t.hour,
                minute: t.minute,
                second: copy_exact_seconds_admitted(&t.second, admit)?,
            };
            let live = usize::try_from(point.second.heap_bytes())
                .map_err(|_| XsdError::Storage(crate::bigint::LimbScratchError::SizeOverflow))?;
            let (_y, _m, _d, h, mi, s) =
                add_seconds_decimal_admitted(XsdDatatype::Time, &point, &delta, &mut |layout| {
                    admit(layout.with_live(live)?)
                })?;
            Ok(Time {
                hour: h,
                minute: mi,
                second: s,
                tz: Some(new),
            })
        }
    }
}

// ── Calendar-action classifier ────────────────────────────────────────────────────

/// How a temporal sort receives a duration's MONTHS component (XML Schema Appendix
/// E's addition table, generalized to the Gregorian family below it).
///
/// Durations form a partially ordered abelian group `D = Y ⊕ T`, the direct sum of
/// a months summand and a seconds summand meeting only at zero. Instants are a
/// genuine **torsor** under the seconds summand `T` — free, transitive, invertible,
/// which is why `dateTime − dateTime` always yields a determinate `dayTimeDuration`
/// — but only a **non-associative retraction** under the months summand `Y`:
/// `(2024-01-31 + P1M) + P1M ≠ 2024-01-31 + P2M`. That non-associativity is the
/// entire reason a duration must be applied months-first-then-seconds
/// (XML Schema Appendix E) rather than either order being equally valid, and it is
/// why the eight temporal sorts need a genuine classification of "how" a months
/// component is received rather than one free action shared by all of them.
#[cfg_attr(test, derive(Debug))]
#[derive(Clone, Copy, PartialEq, Eq)]
enum MonthAction {
    /// The months component shifts the sort's absolute month count with no
    /// reference month to clamp against (`ℤ` acts freely) — `xsd:gYearMonth`.
    Free,
    /// The months component shifts year+month, then the day-of-month is
    /// clamped to the target month's last day: a real calendar year is
    /// known, so the clamp is always a real value, never a fabrication —
    /// `dateTime`/`date`, the two instant sorts, driven through [`drive`].
    Clamped,
    /// `gMonthDay`'s months component. Unlike every other [`MonthAction`]
    /// variant this is never evaluated on its own: `gMonthDay` always pairs
    /// it with [`SecondAction::GMonthDayComposite`] (see [`actions`]), and
    /// [`drive_gregorian`] intercepts that pair before the ordinary
    /// months-then-seconds dispatch below and hands both components to
    /// [`gmonthday_shift`] together. That function's doc explains why: a
    /// composite `PnMmD` duration's year-independence is one question about
    /// the FINISHED `(month, day)`, not two separate per-component
    /// questions — deciding the months half alone (as this variant's name
    /// might suggest) is the exact defect [`gmonthday_shift`] replaces. This
    /// variant exists only so [`actions`]'s classification match stays total
    /// and honest about which sort receives this behavior.
    GMonthDayComposite,
    /// The months component acts through the quotient map `ℤ → ℤ/12`, not a
    /// dropped carry: XSD 1.1 Part 2 §3.3.13 makes `gMonth` a recurring month with
    /// no year field, so there is no year to carry into and no field is fabricated
    /// by reducing modulo 12 — `xsd:gMonth`.
    Cyclic12,
    /// The months component must lie in the subgroup `12ℤ` (a whole number of
    /// years) — `xsd:gYear` has no month field to receive a fractional-year shift.
    Divisible12,
    /// `gDay`'s months component. Like [`MonthAction::GMonthDayComposite`], never
    /// evaluated on its own: `gDay` always pairs it with
    /// [`SecondAction::GDayComposite`] (see [`actions`]), and [`drive_gregorian`]
    /// intercepts that pair before the ordinary months-then-seconds dispatch below
    /// and hands both components to [`gday_shift`] together, one field narrower
    /// than [`gmonthday_shift`] (`gDay` has no month field of its own to fix an
    /// anchor's month at, so [`gday_shift`] anchors over every `(year, month)`
    /// PAIR in one 400-year period instead of `gmonthday_shift`'s year-only
    /// anchor set — see that function's doc). A composite `PnMmD` duration's
    /// month-independence is one question about the FINISHED day, not two
    /// separate per-component questions — deciding the months half alone by a
    /// `day <= 28` sufficient condition (this variant's previous behavior, before
    /// this composite conversion) is the exact defect [`gday_shift`] replaces: it
    /// refused every determinate day-29/30/31 case (`---31 + P1D`, `---29 - P1D`,
    /// `---31 + P1M1D`, the entire `±146,097·k`-day class) even though the
    /// FINISHED answer is invariant from every real `(year, month)` anchor. This
    /// variant exists only so [`actions`]'s classification match stays total and
    /// honest about which sort receives this behavior.
    GDayComposite,
    /// The sort has no months field at all — a nonzero months component is a type
    /// error (`xsd:time`).
    Absent,
}

/// How a temporal sort receives a duration's SECONDS component. See
/// [`MonthAction`]'s doc for the algebraic reason months and seconds need
/// independent classification rather than one shared action.
#[cfg_attr(test, derive(Debug))]
#[derive(Clone, Copy, PartialEq, Eq)]
enum SecondAction {
    /// The seconds component shifts the full (date, time-of-day) point with no
    /// truncation — `xsd:dateTime`.
    Free,
    /// The seconds component is applied at midnight and only the resulting date is
    /// kept; a sub-day remainder never errors — `xsd:date`.
    MidnightTruncating,
    /// The seconds component shifts the time-of-day, wrapping across an implicit
    /// day boundary that is discarded afterward — `xsd:time`.
    CyclicDay,
    /// `gMonthDay`'s seconds (day-count) component. Always paired with
    /// [`MonthAction::GMonthDayComposite`] — see that variant's doc for why
    /// gMonthDay's months and days components are decided together, by
    /// [`gmonthday_shift`], rather than through this action's ordinary
    /// dispatch point below.
    GMonthDayComposite,
    /// `gDay`'s seconds (day-count) component. Always paired with
    /// [`MonthAction::GDayComposite`] — see that variant's doc for why gDay's
    /// months and days components are decided together, by [`gday_shift`],
    /// rather than through this action's ordinary dispatch point below.
    GDayComposite,
    /// The sort has no seconds field at all — a nonzero seconds component is a
    /// type error (`xsd:gYearMonth`, `xsd:gYear`, `xsd:gMonth`).
    Absent,
}

/// Classify `datatype`'s reception of a duration's months and seconds components
/// (XML Schema Appendix E's addition table, generalized to the Gregorian family —
/// see [`MonthAction`]/[`SecondAction`]).
///
/// The match is exhaustive over **every** [`XsdDatatype`] variant, not just the
/// eight temporal sorts that receive a nonzero component: every non-temporal
/// datatype genuinely has no months field and no seconds field, so it classifies
/// as `(Absent, Absent)` — the same "no such field" answer `xsd:time` gives for
/// months. `XsdDatatype` is `#[non_exhaustive]` to downstream crates only; this
/// module is the defining crate, so the no-wildcard match is legal and total
/// coverage means adding a new `XsdDatatype` variant anywhere in the crate is a
/// compile error here until it is classified, not a silent gap.
const fn actions(datatype: XsdDatatype) -> (MonthAction, SecondAction) {
    match datatype {
        XsdDatatype::DateTime | XsdDatatype::DateTimeStamp => {
            (MonthAction::Clamped, SecondAction::Free)
        }
        XsdDatatype::Date => (MonthAction::Clamped, SecondAction::MidnightTruncating),
        XsdDatatype::Time => (MonthAction::Absent, SecondAction::CyclicDay),
        XsdDatatype::GYearMonth => (MonthAction::Free, SecondAction::Absent),
        XsdDatatype::GYear => (MonthAction::Divisible12, SecondAction::Absent),
        XsdDatatype::GMonth => (MonthAction::Cyclic12, SecondAction::Absent),
        XsdDatatype::GMonthDay => (
            MonthAction::GMonthDayComposite,
            SecondAction::GMonthDayComposite,
        ),
        XsdDatatype::GDay => (MonthAction::GDayComposite, SecondAction::GDayComposite),
        XsdDatatype::Integer
        | XsdDatatype::Long
        | XsdDatatype::Int
        | XsdDatatype::Short
        | XsdDatatype::Byte
        | XsdDatatype::UnsignedLong
        | XsdDatatype::UnsignedInt
        | XsdDatatype::UnsignedShort
        | XsdDatatype::UnsignedByte
        | XsdDatatype::NonNegativeInteger
        | XsdDatatype::PositiveInteger
        | XsdDatatype::NonPositiveInteger
        | XsdDatatype::NegativeInteger
        | XsdDatatype::Decimal
        | XsdDatatype::Float
        | XsdDatatype::Double
        | XsdDatatype::Boolean
        | XsdDatatype::String
        | XsdDatatype::NormalizedString
        | XsdDatatype::Token
        | XsdDatatype::AnyUri
        | XsdDatatype::Duration
        | XsdDatatype::DayTimeDuration
        | XsdDatatype::YearMonthDuration
        | XsdDatatype::HexBinary
        | XsdDatatype::Base64Binary => (MonthAction::Absent, SecondAction::Absent),
    }
}

/// Apply `dur` to `point`: the months component first (with the day-of-month
/// clamped against the target month, XML Schema Appendix E), then the seconds
/// component — the order is load-bearing, see [`MonthAction`]'s doc. A zero
/// component is skipped entirely regardless of its action, which is what makes
/// "zero duration → identity" uniform across every sort instead of a case worked
/// out per sort, and what spares a pure-seconds duration `shift_year_month`'s
/// multiplication for a no-op month step.
///
/// `month_action`/`second_action` come from [`actions`]. Only
/// [`MonthAction::Clamped`]/[`MonthAction::Absent`] and [`SecondAction::Free`]/
/// [`SecondAction::MidnightTruncating`]/[`SecondAction::CyclicDay`] are executed
/// here, for `dateTime`/`date`/`time`; the remaining actions — including
/// [`MonthAction::GMonthDayComposite`], `gMonthDay`'s own composite
/// months-and-days action — belong to the Gregorian family, whose values
/// carry optional fields and no time-of-day, so they are not shaped like a
/// `CalendarPoint` and are not driven through it; [`actions`] never pairs a
/// `CalendarPoint` sort with [`MonthAction::GMonthDayComposite`], so this
/// function structurally never receives it in practice, and the match arm
/// below exists only to keep the match total.
fn drive(
    datatype: XsdDatatype,
    month_action: MonthAction,
    second_action: SecondAction,
    point: CalendarPoint,
    dur: &Duration,
    admit: &mut impl FnMut(
        crate::exact::cost::NumericOperationLayout,
    ) -> Result<(), crate::bigint::LimbScratchError>,
) -> Result<CalendarPoint, XsdError> {
    let point = if dur.months == 0 {
        point
    } else {
        match month_action {
            MonthAction::Clamped => {
                let (y, m) = shift_year_month(datatype, point.year, point.month, dur.months)?;
                let day = point.day.min(days_in_month(y, m));
                CalendarPoint {
                    year: y,
                    month: m,
                    day,
                    ..point
                }
            }
            MonthAction::Absent => {
                return Err(XsdError::TypeMismatch {
                    reason: "this temporal sort has no months field to receive a duration's months component",
                });
            }
            MonthAction::Free
            | MonthAction::Cyclic12
            | MonthAction::Divisible12
            | MonthAction::GDayComposite
            | MonthAction::GMonthDayComposite => {
                return Err(XsdError::TypeMismatch {
                    reason: "this calendar action applies only to the Gregorian family, which this driver does not carry a CalendarPoint for",
                });
            }
        }
    };
    if dur.seconds.is_zero() {
        return Ok(point);
    }
    match second_action {
        SecondAction::Free | SecondAction::MidnightTruncating | SecondAction::CyclicDay => {
            use crate::bigint::LimbScratchError::SizeOverflow;
            let live = usize::try_from(point.second.heap_bytes())
                .map_err(|_| XsdError::Storage(SizeOverflow))?;
            let (y, m, d, h, mi, s) =
                add_seconds_decimal_admitted(datatype, &point, &dur.seconds, &mut |layout| {
                    admit(layout.with_live(live)?)
                })?;
            Ok(CalendarPoint {
                year: y,
                month: m,
                day: d,
                hour: h,
                minute: mi,
                second: s,
            })
        }
        SecondAction::Absent | SecondAction::GMonthDayComposite | SecondAction::GDayComposite => {
            Err(XsdError::TypeMismatch {
                reason: "this temporal sort has no free-form seconds field for a duration's seconds component",
            })
        }
    }
}

/// Convert a duration's seconds component into a whole day count, or reject a
/// sub-day remainder. Universal precondition across **all five** Gregorian
/// sorts, checked before any [`SecondAction`]-specific dispatch: no Gregorian
/// type has an hour/minute/second field (XSD 1.1 Part 2 §3.3.9–§3.3.13), so —
/// unlike the reference implementation, which silently drops such precision —
/// this crate refuses to fabricate a day count that ignores it.
fn gregorian_whole_days_admitted(
    datatype: XsdDatatype,
    seconds: &Decimal,
    admit: &mut impl FnMut(
        crate::exact::cost::NumericOperationLayout,
    ) -> Result<(), crate::bigint::LimbScratchError>,
) -> Result<i64, XsdError> {
    if !seconds.is_integer() {
        return Err(XsdError::TypeMismatch {
            reason: "no Gregorian type has a time-of-day field: a duration's seconds component must be an exact whole number of days",
        });
    }
    use crate::bigint::LimbScratchError::SizeOverflow;
    let whole = seconds
        .try_to_integer_truncated_admitted(admit)
        .map_err(XsdError::Storage)?;
    let live = usize::try_from(whole.heap_bytes()).map_err(|_| XsdError::Storage(SizeOverflow))?;
    let (days, remainder) = whole
        .try_div_rem_admitted(&Integer::from_i128(SECS_PER_DAY), &mut |layout| {
            admit(layout.with_live(live)?)
        })
        .map_err(|error| match error {
            crate::exact::ExactOperationError::Value(error) => XsdError::Exact(error),
            crate::exact::ExactOperationError::Storage(error) => XsdError::Storage(error),
        })?;
    if !remainder.is_zero() {
        return Err(XsdError::TypeMismatch {
            reason: "no Gregorian type has a time-of-day field: a duration's seconds component must be an exact whole number of days",
        });
    }
    days.to_i64()
        .map_err(|_| arith_overflow(datatype, "gregorian day-count overflow"))
}

/// A Gregorian value's `(year, month, day)` fields, the shape [`drive_gregorian`]
/// takes and returns — named so its signature does not trip
/// `clippy::type_complexity`.
type GregorianFields = (Option<i64>, Option<u8>, Option<u8>);

/// The gMonthDay year-independence oracle and answer, computed together:
/// anchor the source `(month, day)` at every year in
/// [`GMONTHDAY_ANCHOR_YEARS`] (one full 400-year Gregorian period) where that
/// date is real, walk EACH anchor through the complete anchored Appendix E
/// computation — `dur_months` first, with the day-of-month clamped against
/// the now-known real target year, then `whole_days` as a plain civil-day
/// walk — and accept iff every anchor lands on the same `(month, day)`.
///
/// Because the calendar's leap pattern is exactly periodic with period 400
/// years (see [`GMONTHDAY_ANCHOR_YEARS`]'s doc), scanning one full period is
/// scanning every anchor year that could ever exist for the source date —
/// sound and complete BY CONSTRUCTION, not by a curated set of probe years or
/// a closed-form leap-rule argument that has to be independently proven
/// correct — TRUE for any `dur_months`/`whole_days` magnitude, not just the
/// ones a bounded test grid happens to try (see the reduce-first argument
/// ahead of the anchor loop below, which is what makes that true in code, not
/// only in this paragraph). This replaces, and SUBSUMES, everything the
/// earlier per-arm implementation needed to decide the same question:
///
/// - the three-probe day-shift unanimity check (probing every reachable
///   adjacent-year leap pattern) — every anchor's own walk already realizes
///   whichever pattern applies to it, so there is no pattern set to curate;
/// - the closed-form Feb-29 month-shift rule (whether a carry is a multiple
///   of 4/400) — the same reasoning, done directly instead of algebraically;
/// - the `±364`-day magnitude guard — deleted outright. That guard existed
///   because a *bounded* probe set could be fooled by a walk long enough to
///   re-agree by 4-year-cycle coincidence while still being century-dependent
///   (`P1461D`, four years plus a day). A full-period anchor walk cannot be
///   fooled that way for any magnitude: every anchor gets its own complete
///   walk, so an enormous `whole_days` (or `dur_months`) never widens the
///   probe set, only the reduce-first step ahead of the loop below, which
///   collapses it back to a fixed `0..400`/`0..146_097` window before any
///   anchor arithmetic runs — genuinely `O(1)` checked-arithmetic work per
///   anchor, independent of the input magnitude, not merely bounded by a
///   wide-enough integer type;
/// - the per-arm ordering defect this fix was written for: because this one
///   function decides the FINISHED `(month, day)` — months, then days, both
///   inside the same per-anchor walk — a composite `PnMmD` duration's
///   year-independence is one question about that finished result, never two
///   separate questions asked of an unfinished intermediate. The previous
///   per-arm split asked "is the months-only shift year-independent?" before
///   the days shift ever ran, so `--01-31 + P1M1D` was refused by the months
///   half alone even though the FINISHED answer (`--03-01`, from every leap
///   or non-leap anchor) never depends on the anchor year at all.
///
/// The pure-month case (`whole_days == 0`) and the pure-day case
/// (`dur_months == 0`) are deliberately NOT special-cased: both are
/// composites with one zero component, and [`drive_gregorian`] routes them
/// through this same function rather than through their own closed-form or
/// probe-based paths — one function, one truth, instead of several rules
/// that can silently drift apart from each other (exactly how the defect
/// this replaces was introduced: two independently-maintained per-arm rules,
/// each locally sound, whose composition was not).
///
/// Cost: [`GMONTHDAY_ANCHOR_YEARS`] has exactly 400 years, so this is at most
/// 400 iterations of small, fixed-width `i64`/`i128` civil-day/month
/// arithmetic — a cold-path cost (Gregorian duration arithmetic is never a
/// hot loop) of low single-digit microseconds, negligible next to the
/// correctness it buys, and INDEPENDENT of `dur_months`/`whole_days`'s
/// magnitude (see the reduce-first step below).
///
/// ## Reduce first, by exact periodicity (an F2 fix)
///
/// `dur_months`/`whole_days` are full `i64`s — a duration can carry
/// `P400000000000000000M`, i.e. a ~3.3e16-year month carry. Anchoring THAT
/// carry directly (`anchor_year + dur_months/12`) hands
/// [`days_from_civil`]/[`civil_from_days`] a year far outside any calendar a
/// caller could mean, and previously (before those two functions were made
/// `i128`-internal — see their docs) that reached an UNCHECKED `i64` multiply
/// on the hot path of every anchor, wrapping silently in release and
/// panicking in a debug/overflow-checks build for a well-formed literal — a
/// real regression, not a hypothetical one (`--01-15 + P400000000000000000M`
/// used to answer `--05-15` via a closed form; the per-arm rewrite this
/// function replaced made it either wrap to a wrong refusal or panic).
///
/// `days_from_civil`/`civil_from_days` being `i128`-internal already closes
/// that hole generically (any `i64` year is safe there now). This function
/// ALSO reduces first, belt-and-suspenders, for the same reason
/// `MonthAction::Cyclic12` (`drive_gregorian`'s gMonth arm) reduces before
/// touching an anchor: the finished `(month, day)` this function decides
/// depends on an anchor's year ONLY through that year's position in the
/// 400-year Gregorian cycle. `days_from_civil`'s own `era * 146_097` term is
/// exactly the statement that `days_from_civil(y + 400, m, d) ==
/// days_from_civil(y, m, d) + 146_097` for EVERY `y` (only `era` changes by
/// exactly 1 per 400 years; `yoe`/`doy`/`doe` are unchanged, since they are
/// computed modulo the 400-year offset). Symmetrically,
/// `civil_from_days(x + 146_097)` names the same `(month, day)` as
/// `civil_from_days(x)` for every `x` (only the returned year differs, by
/// exactly 400). Two consequences, each independently sound:
///
/// - Splitting `dur_months` into `(carry_years, month_offset) =
///   (dur_months.div_euclid(12), dur_months.rem_euclid(12))` and then
///   reducing `carry_years.rem_euclid(400)` before it ever reaches an
///   anchor's year shifts every anchor's target year by some exact multiple
///   of 400 relative to the true (unreduced) target year — which shifts that
///   anchor's `base` day count by the SAME multiple of 146_097 (the identity
///   above) and leaves `days_in_month`/the finished `(month, day)` completely
///   unchanged (`days_in_month` is itself 400-year-periodic, by the same leap
///   rule [`GMONTHDAY_ANCHOR_YEARS`]'s doc gives).
/// - Reducing `whole_days.rem_euclid(146_097)` before adding it to `base`
///   changes the total by some exact multiple of 146_097, which — by the
///   identity above — cannot change `civil_from_days`'s `(month, day)`
///   output either.
///
/// Both reductions together permute the (already exhaustive) 400-anchor set
/// within an equivalent window and cannot change the agreement verdict or the
/// agreed `(month, day)` — only the (never-returned) year differs from the
/// true, unreduced computation. `bounded_months_delta` therefore lands in
/// `0..=4799` and `bounded_whole_days` in `0..=146_096` for ANY `i64`
/// `dur_months`/`whole_days`, so `y1` stays within roughly
/// `GMONTHDAY_ANCHOR_YEARS`'s own window plus 400 years and one month carry —
/// nowhere near any overflow boundary, checked or not — restoring every
/// pre-regression large-carry answer with NO ceiling at all (there is none in
/// the true value space either): `--01-15 + P303032819133169872M` (the
/// bisected wrap point) answers instead of refusing, and
/// `--01-15 + P400000000000000000M` answers `--05-15` again.
fn gmonthday_shift(
    datatype: XsdDatatype,
    month: u8,
    day: u8,
    dur_months: i64,
    whole_days: i64,
) -> Result<(u8, u8), XsdError> {
    // `div_euclid`/`rem_euclid` never panic for these operands (only division by
    // zero or by -1 at `i64::MIN` can, and the divisors here are the constants 12,
    // 400, and 146_097), so this decomposition is total over every `i64`
    // `dur_months`/`whole_days` — see the doc above for why it is also SOUND.
    let carry_years = dur_months.div_euclid(12);
    let month_offset = dur_months.rem_euclid(12); // 0..=11
    let carry_years_mod400 = carry_years.rem_euclid(400); // 0..=399
    let bounded_months_delta = carry_years_mod400 * 12 + month_offset; // 0..=4799

    let bounded_whole_days = whole_days.rem_euclid(146_097); // 0..=146_096

    let mut agreed: Option<(u8, u8)> = None;
    for anchor_year in GMONTHDAY_ANCHOR_YEARS {
        if day > days_in_month(anchor_year, month) {
            continue; // not a real anchor for this source date (matters only for --02-29)
        }
        let (y1, m1) = shift_year_month(datatype, anchor_year, month, bounded_months_delta)?;
        let d1 = day.min(days_in_month(y1, m1));
        let base = days_from_civil(y1, m1, d1);
        let shifted = base
            .checked_add(i128::from(bounded_whole_days))
            .ok_or_else(|| arith_overflow(datatype, "gMonthDay arithmetic overflow"))?;
        let (_, m2, d2) = civil_from_days(shifted);
        match agreed {
            None => agreed = Some((m2, d2)),
            Some(first) if first != (m2, d2) => {
                return Err(XsdError::TypeMismatch {
                    reason: "gMonthDay: the shifted (month, day) depends on which year it starts in",
                });
            }
            Some(_) => {}
        }
    }
    Ok(agreed.expect(
        "every valid gMonthDay (month, day) source has at least one anchor in a full 400-year Gregorian period",
    ))
}

/// The gDay month-independence oracle and answer, computed together — one
/// field narrower than [`gmonthday_shift`], on the identical construction.
///
/// `gMonthDay` carries `month` as part of its own value, so
/// [`gmonthday_shift`] anchors that FIXED month at every YEAR in one 400-year
/// period. `gDay` carries no month at all, so there is no fixed month to
/// anchor: the anchor set here is every `(year, month)` PAIR in one full
/// 400-year period ([`GMONTHDAY_ANCHOR_YEARS`] × all twelve months) for which
/// the source `day` is real. Each anchor is walked through the exact same
/// Appendix E computation `gmonthday_shift` uses — `dur_months` first,
/// landing the anchor on some target `(year, month)` with the day clamped
/// against that target month's real length, then `whole_days` as a plain
/// civil-day walk — and the shift is accepted iff every anchor's walk lands
/// on the SAME DAY. Only the day is compared: the landed month is not part of
/// a `gDay` value (unlike `gmonthday_shift`, which compares the landed
/// `(month, day)` pair, because gMonthDay's month is a real output field).
///
/// This is the composite construction [`MonthAction::GDayComposite`]'s doc
/// promises: because months-then-days is decided as one walk per anchor,
/// month-independence of a composite `PnMmD` duration is one question about
/// the FINISHED day, not two separate per-component questions — the same
/// defect [`gmonthday_shift`] closed for `gMonthDay`, closed here for `gDay`.
/// The two old per-arm rules this replaces (`MonthAction::IdentityIfSafe`'s
/// `day <= 28` sufficient condition and `SecondAction::MonthIndependentDays`'
/// `1..=28` target-range check) each asked a SUFFICIENT question — "is this
/// day small enough that no month could possibly matter?" — rather than the
/// actual necessary-and-sufficient one this function answers by construction,
/// so they refused every determinate case a day-29/30/31 source or a
/// crossing-into-29/30/31 target ever produced (`---31 + P1D`, `---29 - P1D`,
/// `---31 + P1M1D`, and the entire `±146,097·k`-day class, among others).
///
/// Reduce-first (months carry reduced mod 4800 = 400 years' worth, whole-day
/// carry reduced mod 146,097) is the identical periodicity argument
/// [`gmonthday_shift`]'s doc proves in full — the calendar's leap pattern and
/// day-count period are both properties of the shared 400-year Gregorian
/// cycle, not of `gMonthDay`'s value shape, so the same proof carries over
/// unchanged; it is not repeated here.
///
/// Cost: ~400 years × 12 months = 4800 anchors, each `O(1)` checked
/// arithmetic — twelve times [`gmonthday_shift`]'s own per-call cost, still a
/// cold-path, low single-digit-microsecond-to-millisecond cost (Gregorian
/// duration arithmetic is never a hot loop), negligible next to the
/// correctness it buys, and independent of `dur_months`/`whole_days`'s
/// magnitude for the same reduce-first reason.
fn gday_shift(
    datatype: XsdDatatype,
    day: u8,
    dur_months: i64,
    whole_days: i64,
) -> Result<u8, XsdError> {
    let carry_years = dur_months.div_euclid(12);
    let month_offset = dur_months.rem_euclid(12); // 0..=11
    let carry_years_mod400 = carry_years.rem_euclid(400); // 0..=399
    let bounded_months_delta = carry_years_mod400 * 12 + month_offset; // 0..=4799

    let bounded_whole_days = whole_days.rem_euclid(146_097); // 0..=146_096

    let mut agreed: Option<u8> = None;
    for anchor_year in GMONTHDAY_ANCHOR_YEARS {
        for anchor_month in 1u8..=12 {
            if day > days_in_month(anchor_year, anchor_month) {
                continue; // not a real anchor for this source day
            }
            let (y1, m1) =
                shift_year_month(datatype, anchor_year, anchor_month, bounded_months_delta)?;
            let d1 = day.min(days_in_month(y1, m1));
            let base = days_from_civil(y1, m1, d1);
            let shifted = base
                .checked_add(i128::from(bounded_whole_days))
                .ok_or_else(|| arith_overflow(datatype, "gDay arithmetic overflow"))?;
            let (_, _m2, d2) = civil_from_days(shifted);
            match agreed {
                None => agreed = Some(d2),
                Some(first) if first != d2 => {
                    return Err(XsdError::TypeMismatch {
                        reason: "gDay: the shifted day depends on which month it starts in",
                    });
                }
                Some(_) => {}
            }
        }
    }
    Ok(agreed.expect(
        "every valid gDay day has at least one (year, month) anchor in a full 400-year Gregorian period",
    ))
}

/// Apply `dur` to a Gregorian value's `(year, month, day)` fields through the
/// calendar-action classifier ([`actions`]). Companion to [`drive`], which
/// serves `dateTime`/`date`/`time`: Gregorian values carry optional fields and
/// no time-of-day, so they are not shaped like a [`CalendarPoint`] and are
/// driven separately here, over the same [`MonthAction`]/[`SecondAction`]
/// vocabulary — which is why [`drive`]'s own match has a permanent (never
/// executed from that function) arm for every action realized below, and this
/// function returns the mirror-image permanent `TypeMismatch` for the three
/// [`SecondAction`] variants ([`SecondAction::Free`],
/// [`SecondAction::MidnightTruncating`], [`SecondAction::CyclicDay`]) and the
/// two [`MonthAction`] variants ([`MonthAction::Absent`], and
/// [`MonthAction::Clamped`] — `dateTime`/`date`'s own instant-only clamp,
/// distinct from `gMonthDay`'s [`MonthAction::GMonthDayComposite`] and
/// `gDay`'s [`MonthAction::GDayComposite`], which this function intercepts
/// and answers through [`gmonthday_shift`]/[`gday_shift`] respectively before
/// the per-field dispatch below ever runs) that no Gregorian sort's
/// classification ever selects.
///
/// Months are applied first, then days — the order is load-bearing, see
/// [`MonthAction`]'s doc — and a zero component is skipped entirely, which is
/// what makes "zero duration → identity" uniform here too.
fn drive_gregorian(
    datatype: XsdDatatype,
    month_action: MonthAction,
    second_action: SecondAction,
    fields: GregorianFields,
    dur: &Duration,
    admit: &mut impl FnMut(
        crate::exact::cost::NumericOperationLayout,
    ) -> Result<(), crate::bigint::LimbScratchError>,
) -> Result<GregorianFields, XsdError> {
    let (year, month, day) = fields;
    if (month_action, second_action)
        == (
            MonthAction::GMonthDayComposite,
            SecondAction::GMonthDayComposite,
        )
    {
        // gMonthDay: intercepted here, before the per-field months-then-days
        // dispatch below, because Appendix E's months-then-days order means
        // the composite's year-independence is one question about the
        // FINISHED (month, day), never two separate per-component questions
        // — see `gmonthday_shift`'s doc.
        let whole_days = if dur.seconds.is_zero() {
            0
        } else {
            gregorian_whole_days_admitted(datatype, &dur.seconds, admit)?
        };
        if dur.months == 0 && whole_days == 0 {
            return Ok((year, month, day)); // zero duration → identity
        }
        let m = month.unwrap_or(1);
        let d = day.unwrap_or(1);
        let (nm, nd) = gmonthday_shift(datatype, m, d, dur.months, whole_days)?;
        return Ok((None, Some(nm), Some(nd)));
    }

    if (month_action, second_action) == (MonthAction::GDayComposite, SecondAction::GDayComposite) {
        // gDay: intercepted here for the same reason gMonthDay is above — a
        // gDay has no month field, so a composite `PnMmD` duration's
        // month-independence is one question about the FINISHED day, decided
        // by walking every `(year, month)` anchor through the complete
        // Appendix E computation, never by deciding the months half and days
        // half separately (the exact defect this replaces — see
        // `gday_shift`'s doc).
        let whole_days = if dur.seconds.is_zero() {
            0
        } else {
            gregorian_whole_days_admitted(datatype, &dur.seconds, admit)?
        };
        if dur.months == 0 && whole_days == 0 {
            return Ok((year, month, day)); // zero duration → identity
        }
        let d = day.unwrap_or(1);
        let nd = gday_shift(datatype, d, dur.months, whole_days)?;
        return Ok((None, None, Some(nd)));
    }

    let (year, month, day) = if dur.months == 0 {
        (year, month, day)
    } else {
        match month_action {
            MonthAction::Free => {
                // gYearMonth: `ℤ` acts freely on absolute months — exact,
                // checked arithmetic via the same `shift_year_month` the
                // CalendarPoint driver uses for `dateTime`/`date`.
                let (y, m) =
                    shift_year_month(datatype, year.unwrap_or(0), month.unwrap_or(1), dur.months)?;
                (Some(y), Some(m), day)
            }
            MonthAction::Divisible12 => {
                // gYear: the subgroup 12ℤ — a duration must be a whole number
                // of years, or gYear has no month field to receive the
                // remainder.
                if dur.months % 12 != 0 {
                    return Err(XsdError::TypeMismatch {
                        reason: "gYear has no month field: a duration's months component must be a whole number of years",
                    });
                }
                // Same lexical-year-domain fact as `shift_year_month`: the lexical
                // space is symmetric (`-i64::MAX..=i64::MAX`), so `i64::MIN` is not
                // a representable year. `checked_add` alone would let it through
                // (it is a valid `i64`), so it is rejected explicitly here too.
                let y = year
                    .unwrap_or(0)
                    .checked_add(dur.months / 12)
                    .filter(|y| *y != i64::MIN)
                    .ok_or_else(|| arith_overflow(datatype, "gYear arithmetic overflow"))?;
                (Some(y), None, day)
            }
            MonthAction::Cyclic12 => {
                // gMonth: the quotient map ℤ → ℤ/12, not a dropped carry —
                // XSD 1.1 Part 2 §3.3.13 makes gMonth a recurring month with
                // no year field, so there is no year to carry into and no
                // field is fabricated by reducing modulo 12.
                //
                // Overflow-safety argument (style of `Decimal::cmp_exact`,
                // numeric.rs:73-88): reduce FIRST. `dur.months.rem_euclid(12)`
                // of any `i64` is in `0..=11`; `month - 1` (month in
                // `1..=12`) is in `0..=11`; their sum is therefore in
                // `0..=22`, strictly within `i64` range, so plain
                // (non-checked) arithmetic is provably safe here — there is
                // no overflow path to guard, for any `i64` months value.
                let m = month.unwrap_or(1);
                let m0 = i64::from(m) - 1 + dur.months.rem_euclid(12);
                (None, Some((m0 % 12 + 1) as u8), day)
            }
            MonthAction::GDayComposite => {
                // gDay's months component is always intercepted at the top of
                // this function (paired with `SecondAction::GDayComposite`)
                // and answered jointly with the days component via
                // `gday_shift`, never through this per-field dispatch — see
                // that function's doc and the interception at the top of
                // `drive_gregorian`. This arm exists only to keep the match
                // total.
                return Err(XsdError::TypeMismatch {
                    reason: "gDay is intercepted before this per-field dispatch — see drive_gregorian's composite branch",
                });
            }
            MonthAction::GMonthDayComposite => {
                // gMonthDay's months component is always intercepted at the
                // top of this function (paired with
                // `SecondAction::GMonthDayComposite`) and answered jointly
                // with the days component via `gmonthday_shift`, never
                // through this per-field dispatch — see that function's doc
                // and the interception at the top of `drive_gregorian`. This
                // arm exists only to keep the match total.
                return Err(XsdError::TypeMismatch {
                    reason: "gMonthDay is intercepted before this per-field dispatch — see drive_gregorian's composite branch",
                });
            }
            MonthAction::Absent => {
                return Err(XsdError::TypeMismatch {
                    reason: "this Gregorian sort has no months field to receive a duration's months component",
                });
            }
            MonthAction::Clamped => {
                return Err(XsdError::TypeMismatch {
                    reason: "this calendar action applies only to dateTime/date, which this driver does not carry a CalendarPoint for",
                });
            }
        }
    };
    if dur.seconds.is_zero() {
        return Ok((year, month, day));
    }
    // Validate the whole-day precondition even though every remaining arm
    // below rejects outright: both gMonthDay and gDay are always intercepted
    // above before this line runs (a sub-day remainder in their composite
    // seconds component is validated there, via `gregorian_whole_days`
    // called from the interception itself), so every sort that reaches this
    // match has no day field at all — but a caller passing e.g. `PT1H` to
    // `gYearMonth` must still see "not a whole day" rejected before "no day
    // field", matching the diagnostic this function has always given.
    let _whole_days = gregorian_whole_days_admitted(datatype, &dur.seconds, admit)?;
    match second_action {
        SecondAction::GMonthDayComposite => {
            // gMonthDay's days component is always intercepted at the top of
            // this function (paired with `MonthAction::GMonthDayComposite`)
            // and answered jointly with the months component via
            // `gmonthday_shift`, never through this per-field dispatch — see
            // that function's doc and the interception at the top of
            // `drive_gregorian`. This arm exists only to keep the match
            // total.
            Err(XsdError::TypeMismatch {
                reason: "gMonthDay is intercepted before this per-field dispatch — see drive_gregorian's composite branch",
            })
        }
        SecondAction::GDayComposite => {
            // gDay's days component is always intercepted at the top of this
            // function (paired with `MonthAction::GDayComposite`) and
            // answered jointly with the months component via `gday_shift`,
            // never through this per-field dispatch — see that function's
            // doc and the interception at the top of `drive_gregorian`. This
            // arm exists only to keep the match total.
            Err(XsdError::TypeMismatch {
                reason: "gDay is intercepted before this per-field dispatch — see drive_gregorian's composite branch",
            })
        }
        SecondAction::Absent => Err(XsdError::TypeMismatch {
            reason: "this Gregorian sort has no day field to receive a duration's seconds component",
        }),
        SecondAction::Free | SecondAction::MidnightTruncating | SecondAction::CyclicDay => {
            Err(XsdError::TypeMismatch {
                reason: "this calendar action applies only to dateTime/date/time, which this driver carries no fields for",
            })
        }
    }
}

/// Negate a `Duration`'s months and seconds components together (unary minus).
/// A `Duration` is always sign-coherent by construction (`Duration::new`), and
/// negating both components together preserves that — it can never produce a
/// mixed-sign pair, so this function has exactly one arm. Subtraction throughout
/// the general-duration primitives below, and [`subtract_durations`] itself, are
/// both expressed as negate-then-add rather than as their own driver passes.
///
/// **PurRDF extension:** XPath F&O's unary minus is numeric-only
/// (`op:numeric-unary-minus`, §4.2.8) — F&O defines no duration unary minus, and
/// unary plus stays numeric-only in PurRDF too (`+(?duration)` is a type error
/// while `-(?duration)` is not; that asymmetry is deliberate, not an oversight).
///
/// # Examples
///
/// ```
/// use purrdf_xsd::XsdDatatype;
/// use purrdf_xsd::temporal::{negate_duration, parse_duration};
///
/// let d = parse_duration(XsdDatatype::YearMonthDuration, "P1Y2M").unwrap();
/// let negated = negate_duration(&d).unwrap();
/// assert_eq!(negated.canonical_lexical(), "-P1Y2M");
/// assert_eq!(negate_duration(&negated).unwrap().canonical_lexical(), "P1Y2M");
/// ```
pub fn negate_duration(dur: &Duration) -> Result<Duration, XsdError> {
    negate_duration_admitted(dur, &mut |_| Ok(()))
}

/// Negate a duration with checked admission for the copied seconds coefficient.
/// # Errors
/// Preserves month overflow and typed physical storage refusal.
pub fn negate_duration_admitted(
    dur: &Duration,
    admit: &mut impl FnMut(
        crate::exact::cost::NumericOperationLayout,
    ) -> Result<(), crate::bigint::LimbScratchError>,
) -> Result<Duration, XsdError> {
    let months = dur
        .months
        .checked_neg()
        .ok_or_else(|| arith_overflow(dur.datatype, "duration negation overflow"))?;
    use crate::bigint::LimbScratchError::SizeOverflow;
    let bytes =
        usize::try_from(dur.seconds.heap_bytes()).map_err(|_| XsdError::Storage(SizeOverflow))?;
    admit(
        crate::exact::cost::NumericOperationLayout::bytes(bytes, bytes)
            .map_err(XsdError::Storage)?,
    )
    .map_err(XsdError::Storage)?;
    let seconds = dur.seconds.try_neg().map_err(XsdError::Storage)?;
    Duration::new(months, seconds, dur.datatype)
}

/// Add any `xsd:duration` value — regardless of its declared subtype — to a
/// `dateTime`, applying the months component first (clamping the day-of-month
/// against the target month, XML Schema Appendix E) and the seconds component
/// second. This is the general form of [`add_year_month_duration_to_datetime`] and
/// [`add_day_time_duration_to_datetime`] combined: those two remain the F&O-named
/// single-component entry points, but only this function (and its five siblings
/// below) can correctly order a duration whose months and seconds are both
/// nonzero.
///
/// # Examples
///
/// ```
/// use purrdf_xsd::XsdDatatype;
/// use purrdf_xsd::temporal::{add_duration_to_datetime, parse_datetime, parse_duration};
///
/// // Months are applied before days: Jan 30 clamps to Feb 29 (2024 is a leap
/// // year), THEN one day is added, landing on Mar 1 — not Feb 29.
/// let dt = parse_datetime("2024-01-30T00:00:00").unwrap();
/// let dur = parse_duration(XsdDatatype::Duration, "P1M1D").unwrap();
/// let result = add_duration_to_datetime(&dt, &dur).unwrap();
/// assert_eq!(result.canonical_lexical(), "2024-03-01T00:00:00");
/// ```
pub fn add_duration_to_datetime(dt: &DateTime, dur: &Duration) -> Result<DateTime, XsdError> {
    add_duration_to_datetime_admitted(dt, dur, &mut |_| Ok(()))
}

/// Add a duration to a dateTime with checked admission of copied and computed seconds.
/// # Errors
/// Preserves calendar domain errors and native storage refusals.
pub fn add_duration_to_datetime_admitted(
    dt: &DateTime,
    dur: &Duration,
    admit: &mut impl FnMut(
        crate::exact::cost::NumericOperationLayout,
    ) -> Result<(), crate::bigint::LimbScratchError>,
) -> Result<DateTime, XsdError> {
    let (month_action, second_action) = actions(XsdDatatype::DateTime);
    let point = CalendarPoint {
        year: dt.year,
        month: dt.month,
        day: dt.day,
        hour: dt.hour,
        minute: dt.minute,
        second: copy_exact_seconds_admitted(&dt.second, admit)?,
    };
    let point = drive(
        XsdDatatype::DateTime,
        month_action,
        second_action,
        point,
        dur,
        admit,
    )?;
    Ok(DateTime {
        year: point.year,
        month: point.month,
        day: point.day,
        hour: point.hour,
        minute: point.minute,
        second: point.second,
        tz: dt.tz,
    })
}

/// Subtract any `xsd:duration` value from a `dateTime`. See
/// [`add_duration_to_datetime`] for the accepted shapes and the months-before-
/// seconds ordering; subtraction is negate-then-add.
///
/// # Examples
///
/// ```
/// use purrdf_xsd::XsdDatatype;
/// use purrdf_xsd::temporal::{parse_datetime, parse_duration, subtract_duration_from_datetime};
///
/// let dt = parse_datetime("2024-03-01T00:00:00").unwrap();
/// let dur = parse_duration(XsdDatatype::Duration, "P1Y1D").unwrap();
/// let result = subtract_duration_from_datetime(&dt, &dur).unwrap();
/// assert_eq!(result.canonical_lexical(), "2023-02-28T00:00:00");
/// ```
pub fn subtract_duration_from_datetime(
    dt: &DateTime,
    dur: &Duration,
) -> Result<DateTime, XsdError> {
    subtract_duration_from_datetime_admitted(dt, dur, &mut |_| Ok(()))
}

/// Subtract a duration while retaining its negated seconds through calendar work.
/// # Errors
/// Preserves value-space and storage refusals.
pub fn subtract_duration_from_datetime_admitted(
    dt: &DateTime,
    dur: &Duration,
    admit: &mut impl FnMut(
        crate::exact::cost::NumericOperationLayout,
    ) -> Result<(), crate::bigint::LimbScratchError>,
) -> Result<DateTime, XsdError> {
    use crate::bigint::LimbScratchError::SizeOverflow;
    let negated = negate_duration_admitted(dur, admit)?;
    let live = usize::try_from(negated.seconds.heap_bytes())
        .map_err(|_| XsdError::Storage(SizeOverflow))?;
    add_duration_to_datetime_admitted(dt, &negated, &mut |layout| admit(layout.with_live(live)?))
}

/// Add any `xsd:duration` value to a `date`. The seconds component is applied at
/// midnight and only the resulting date is kept (matching
/// [`add_day_time_duration_to_date`]) — a sub-day remainder never errors.
///
/// # Examples
///
/// ```
/// use purrdf_xsd::XsdDatatype;
/// use purrdf_xsd::temporal::{add_duration_to_date, parse_date, parse_duration};
///
/// let d = parse_date("2024-01-31").unwrap();
/// // A sub-day remainder never errors and never changes the date.
/// let unchanged =
///     add_duration_to_date(&d, &parse_duration(XsdDatatype::Duration, "PT1H").unwrap()).unwrap();
/// assert_eq!(unchanged.canonical_lexical(), "2024-01-31");
/// // A whole day rolls the date forward.
/// let rolled =
///     add_duration_to_date(&d, &parse_duration(XsdDatatype::Duration, "P1D").unwrap()).unwrap();
/// assert_eq!(rolled.canonical_lexical(), "2024-02-01");
/// ```
pub fn add_duration_to_date(d: &Date, dur: &Duration) -> Result<Date, XsdError> {
    add_duration_to_date_admitted(d, dur, &mut |_| Ok(()))
}

/// Add a duration to a date with checked exact seconds admission.
/// # Errors
/// Preserves calendar domain errors and native storage refusals.
pub fn add_duration_to_date_admitted(
    d: &Date,
    dur: &Duration,
    admit: &mut impl FnMut(
        crate::exact::cost::NumericOperationLayout,
    ) -> Result<(), crate::bigint::LimbScratchError>,
) -> Result<Date, XsdError> {
    let (month_action, second_action) = actions(XsdDatatype::Date);
    let point = CalendarPoint::midnight(d.year, d.month, d.day);
    let point = drive(
        XsdDatatype::Date,
        month_action,
        second_action,
        point,
        dur,
        admit,
    )?;
    Ok(Date {
        year: point.year,
        month: point.month,
        day: point.day,
        tz: d.tz,
    })
}

/// Subtract any `xsd:duration` value from a `date`. See [`add_duration_to_date`]
/// for the midnight-truncation rule; subtraction is negate-then-add.
///
/// # Examples
///
/// ```
/// use purrdf_xsd::XsdDatatype;
/// use purrdf_xsd::temporal::{parse_date, parse_duration, subtract_duration_from_date};
///
/// let d = parse_date("2024-02-01").unwrap();
/// let result =
///     subtract_duration_from_date(&d, &parse_duration(XsdDatatype::Duration, "P1D").unwrap())
///         .unwrap();
/// assert_eq!(result.canonical_lexical(), "2024-01-31");
/// ```
pub fn subtract_duration_from_date(d: &Date, dur: &Duration) -> Result<Date, XsdError> {
    subtract_duration_from_date_admitted(d, dur, &mut |_| Ok(()))
}

/// Subtract a duration from a date with checked native admission.
/// # Errors
/// Preserves calendar domain errors and native storage refusals.
pub fn subtract_duration_from_date_admitted(
    d: &Date,
    dur: &Duration,
    admit: &mut impl FnMut(
        crate::exact::cost::NumericOperationLayout,
    ) -> Result<(), crate::bigint::LimbScratchError>,
) -> Result<Date, XsdError> {
    use crate::bigint::LimbScratchError::SizeOverflow;
    let negated = negate_duration_admitted(dur, admit)?;
    let live = usize::try_from(negated.seconds.heap_bytes())
        .map_err(|_| XsdError::Storage(SizeOverflow))?;
    add_duration_to_date_admitted(d, &negated, &mut |layout| admit(layout.with_live(live)?))
}

/// Add any `xsd:duration` value to a `time`. The duration's months component must
/// be zero — `xsd:time` has no months field (`MonthAction::Absent`) — while the
/// seconds component wraps across an implicit day boundary that is then discarded,
/// leaving only the resulting time-of-day.
///
/// # Examples
///
/// ```
/// use purrdf_xsd::XsdDatatype;
/// use purrdf_xsd::temporal::{add_duration_to_time, parse_duration, parse_time};
///
/// let t = parse_time("23:00:00").unwrap();
/// let result =
///     add_duration_to_time(&t, &parse_duration(XsdDatatype::Duration, "PT2H").unwrap()).unwrap();
/// assert_eq!(result.canonical_lexical(), "01:00:00");
///
/// // A duration with a nonzero months component is a type error: `time` has no
/// // months field to receive it.
/// let months = parse_duration(XsdDatatype::Duration, "P1M").unwrap();
/// assert!(add_duration_to_time(&t, &months).is_err());
/// ```
pub fn add_duration_to_time(t: &Time, dur: &Duration) -> Result<Time, XsdError> {
    add_duration_to_time_admitted(t, dur, &mut |_| Ok(()))
}

/// Add a duration to a time with checked exact seconds admission.
/// # Errors
/// Preserves calendar domain errors and native storage refusals.
pub fn add_duration_to_time_admitted(
    t: &Time,
    dur: &Duration,
    admit: &mut impl FnMut(
        crate::exact::cost::NumericOperationLayout,
    ) -> Result<(), crate::bigint::LimbScratchError>,
) -> Result<Time, XsdError> {
    let (month_action, second_action) = actions(XsdDatatype::Time);
    let point = CalendarPoint::on_reference_date(
        t.hour,
        t.minute,
        copy_exact_seconds_admitted(&t.second, admit)?,
    );
    let point = drive(
        XsdDatatype::Time,
        month_action,
        second_action,
        point,
        dur,
        admit,
    )?;
    Ok(Time {
        hour: point.hour,
        minute: point.minute,
        second: point.second,
        tz: t.tz,
    })
}

/// Subtract any `xsd:duration` value from a `time`. See [`add_duration_to_time`]
/// for the accepted shapes; subtraction is negate-then-add.
///
/// # Examples
///
/// ```
/// use purrdf_xsd::XsdDatatype;
/// use purrdf_xsd::temporal::{parse_duration, parse_time, subtract_duration_from_time};
///
/// let t = parse_time("01:00:00").unwrap();
/// let result =
///     subtract_duration_from_time(&t, &parse_duration(XsdDatatype::Duration, "PT2H").unwrap())
///         .unwrap();
/// assert_eq!(result.canonical_lexical(), "23:00:00");
/// ```
pub fn subtract_duration_from_time(t: &Time, dur: &Duration) -> Result<Time, XsdError> {
    subtract_duration_from_time_admitted(t, dur, &mut |_| Ok(()))
}

/// Subtract a duration from a time with checked native admission.
/// # Errors
/// Preserves calendar domain errors and native storage refusals.
pub fn subtract_duration_from_time_admitted(
    t: &Time,
    dur: &Duration,
    admit: &mut impl FnMut(
        crate::exact::cost::NumericOperationLayout,
    ) -> Result<(), crate::bigint::LimbScratchError>,
) -> Result<Time, XsdError> {
    use crate::bigint::LimbScratchError::SizeOverflow;
    let negated = negate_duration_admitted(dur, admit)?;
    let live = usize::try_from(negated.seconds.heap_bytes())
        .map_err(|_| XsdError::Storage(SizeOverflow))?;
    add_duration_to_time_admitted(t, &negated, &mut |layout| admit(layout.with_live(live)?))
}

/// Add any `xsd:duration` value to a Gregorian value (`gYearMonth`, `gYear`,
/// `gMonth`, `gMonthDay`, `gDay`), through the calendar-action classifier
/// (`actions`). Where the reference implementation would fabricate an
/// absent field to force an answer (substituting year 0, January, or day 1
/// via JAXP — e.g. `"2024-01"^^gYearMonth + P1D` returning `"2024-01"`
/// unchanged, or `"---31"^^gDay + P1M` returning `"---29"` clamped against a
/// fictitious leap year 0), this function returns a typed error instead: it
/// matches the reference implementation only where its answer is genuinely
/// year-independent. The sole information-losing accept is `gMonth`'s months
/// component, which acts through the quotient map `ℤ → ℤ/12` (XSD 1.1 Part 2
/// §3.3.13 — `gMonth` has no year field for a carry to be dropped from, so
/// none is fabricated by reducing modulo 12).
///
/// # Examples
///
/// ```
/// use purrdf_xsd::XsdDatatype;
/// use purrdf_xsd::temporal::{add_duration_to_gregorian, parse_duration, parse_gregorian};
///
/// // RDF4J's own pinned Gregorian case: year-independent, so it succeeds.
/// let g = parse_gregorian(XsdDatatype::GYearMonth, "2012-10").unwrap();
/// let dur = parse_duration(XsdDatatype::Duration, "P1Y1M").unwrap();
/// let result = add_duration_to_gregorian(&g, &dur).unwrap();
/// assert_eq!(result.canonical_lexical(), "2013-11");
///
/// // `gDay` day 31 has no year-independent answer for "+P1M" (the shift
/// // would depend on a month `gDay` does not carry) — a typed error, not
/// // RDF4J's fabricated `---29` clamped against a fictitious leap year 0.
/// let day = parse_gregorian(XsdDatatype::GDay, "---31").unwrap();
/// let one_month = parse_duration(XsdDatatype::Duration, "P1M").unwrap();
/// assert!(add_duration_to_gregorian(&day, &one_month).is_err());
/// ```
pub fn add_duration_to_gregorian(g: &Gregorian, dur: &Duration) -> Result<Gregorian, XsdError> {
    add_duration_to_gregorian_admitted(g, dur, &mut |_| Ok(()))
}

/// Add a duration to a Gregorian value with admitted whole-day arithmetic.
/// # Errors
/// Preserves calendar domain errors and native storage refusal.
pub fn add_duration_to_gregorian_admitted(
    g: &Gregorian,
    dur: &Duration,
    admit: &mut impl FnMut(
        crate::exact::cost::NumericOperationLayout,
    ) -> Result<(), crate::bigint::LimbScratchError>,
) -> Result<Gregorian, XsdError> {
    let (month_action, second_action) = actions(g.datatype);
    let (year, month, day) = drive_gregorian(
        g.datatype,
        month_action,
        second_action,
        (g.year, g.month, g.day),
        dur,
        admit,
    )?;
    Ok(Gregorian {
        year,
        month,
        day,
        tz: g.tz,
        datatype: g.datatype,
    })
}

/// Subtract any `xsd:duration` value from a Gregorian value. See
/// [`add_duration_to_gregorian`] for the accepted shapes and the
/// fabrication-refusal rule; subtraction is negate-then-add.
///
/// # Examples
///
/// ```
/// use purrdf_xsd::XsdDatatype;
/// use purrdf_xsd::temporal::{
///     parse_duration, parse_gregorian, subtract_duration_from_gregorian,
/// };
///
/// let g = parse_gregorian(XsdDatatype::GYear, "2025").unwrap();
/// let dur = parse_duration(XsdDatatype::Duration, "P1Y").unwrap();
/// let result = subtract_duration_from_gregorian(&g, &dur).unwrap();
/// assert_eq!(result.canonical_lexical(), "2024");
/// ```
pub fn subtract_duration_from_gregorian(
    g: &Gregorian,
    dur: &Duration,
) -> Result<Gregorian, XsdError> {
    subtract_duration_from_gregorian_admitted(g, dur, &mut |_| Ok(()))
}

/// Subtract a duration from a Gregorian value with admitted negation and days.
/// # Errors
/// Preserves calendar domain errors and native storage refusal.
pub fn subtract_duration_from_gregorian_admitted(
    g: &Gregorian,
    dur: &Duration,
    admit: &mut impl FnMut(
        crate::exact::cost::NumericOperationLayout,
    ) -> Result<(), crate::bigint::LimbScratchError>,
) -> Result<Gregorian, XsdError> {
    use crate::bigint::LimbScratchError::SizeOverflow;
    let negated = negate_duration_admitted(dur, admit)?;
    let live = usize::try_from(negated.seconds.heap_bytes())
        .map_err(|_| XsdError::Storage(SizeOverflow))?;
    add_duration_to_gregorian_admitted(g, &negated, &mut |layout| admit(layout.with_live(live)?))
}

// ── Duration ↔ calendar arithmetic (XPath F&O §9.7.5–9.7.14; XML Schema Appendix E) ─
//
// The ten functions below are the F&O-named single-component surface (each takes a
// duration statically declared `yearMonthDuration` or `dayTimeDuration`). Nothing
// inside this workspace calls them — the general `add_duration_to_*` /
// `subtract_duration_from_*` functions above are what any caller dispatching on a
// bare `xsd:duration` tag uses, because only they can order a duration whose
// months and seconds are both nonzero. These ten stay published as the crate's
// F&O-named public surface; they are not dead code.

/// `op:add-yearMonthDuration-to-dateTime`. The day-of-month is clamped to the target
/// month's last day when the original day does not exist there (XML Schema Appendix
/// E, e.g. 2024-01-31 + P1M = 2024-02-29).
pub fn add_year_month_duration_to_datetime(
    dt: &DateTime,
    dur: &Duration,
) -> Result<DateTime, XsdError> {
    require_year_month_duration(dur)?;
    add_duration_to_datetime(dt, dur)
}

/// `op:subtract-yearMonthDuration-from-dateTime`.
pub fn subtract_year_month_duration_from_datetime(
    dt: &DateTime,
    dur: &Duration,
) -> Result<DateTime, XsdError> {
    require_year_month_duration(dur)?;
    subtract_duration_from_datetime(dt, dur)
}

/// `op:add-dayTimeDuration-to-dateTime`.
pub fn add_day_time_duration_to_datetime(
    dt: &DateTime,
    dur: &Duration,
) -> Result<DateTime, XsdError> {
    require_day_time_duration(dur)?;
    add_duration_to_datetime(dt, dur)
}

/// `op:subtract-dayTimeDuration-from-dateTime`.
pub fn subtract_day_time_duration_from_datetime(
    dt: &DateTime,
    dur: &Duration,
) -> Result<DateTime, XsdError> {
    require_day_time_duration(dur)?;
    subtract_duration_from_datetime(dt, dur)
}

/// `op:add-yearMonthDuration-to-date`. Same Appendix E day-clamping rule as
/// [`add_year_month_duration_to_datetime`].
pub fn add_year_month_duration_to_date(d: &Date, dur: &Duration) -> Result<Date, XsdError> {
    require_year_month_duration(dur)?;
    add_duration_to_date(d, dur)
}

/// `op:subtract-yearMonthDuration-from-date`.
pub fn subtract_year_month_duration_from_date(d: &Date, dur: &Duration) -> Result<Date, XsdError> {
    require_year_month_duration(dur)?;
    subtract_duration_from_date(d, dur)
}

/// `op:add-dayTimeDuration-to-date`. The duration is applied at midnight and only the
/// resulting date is kept (per F&O; a `dayTimeDuration` may still roll the date
/// forward or backward by whole days).
pub fn add_day_time_duration_to_date(d: &Date, dur: &Duration) -> Result<Date, XsdError> {
    require_day_time_duration(dur)?;
    add_duration_to_date(d, dur)
}

/// `op:subtract-dayTimeDuration-from-date`.
pub fn subtract_day_time_duration_from_date(d: &Date, dur: &Duration) -> Result<Date, XsdError> {
    require_day_time_duration(dur)?;
    subtract_duration_from_date(d, dur)
}

/// `op:add-dayTimeDuration-to-time`. Applied against an arbitrary reference date
/// (the date is discarded, so wrap-around across midnight is invisible in the
/// result — only the time-of-day is returned).
pub fn add_day_time_duration_to_time(t: &Time, dur: &Duration) -> Result<Time, XsdError> {
    require_day_time_duration(dur)?;
    add_duration_to_time(t, dur)
}

/// `op:subtract-dayTimeDuration-from-time`.
pub fn subtract_day_time_duration_from_time(t: &Time, dur: &Duration) -> Result<Time, XsdError> {
    require_day_time_duration(dur)?;
    subtract_duration_from_time(t, dur)
}

// ── Instant subtraction → dayTimeDuration (XPath F&O §9.7.2–9.7.4) ───────────────

/// `op:subtract-dateTimes`. Both operands must agree on whether they carry a
/// timezone (both, or neither) — see `instant_diff`.
pub fn subtract_datetimes(a: &DateTime, b: &DateTime) -> Result<Duration, XsdError> {
    subtract_datetimes_admitted(a, b, &mut |_| Ok(()))
}

/// Subtract dateTimes with borrowed seconds and staged native admission.
/// # Errors
/// Returns indeterminate timezone mix before allocation and typed storage refusal.
pub fn subtract_datetimes_admitted(
    a: &DateTime,
    b: &DateTime,
    admit: &mut impl FnMut(
        crate::exact::cost::NumericOperationLayout,
    ) -> Result<(), crate::bigint::LimbScratchError>,
) -> Result<Duration, XsdError> {
    let a_inst = Instant {
        days: days_from_civil(a.year, a.month, a.day),
        hour: a.hour,
        minute: a.minute,
        second: &a.second,
        tz: a.tz,
    };
    let b_inst = Instant {
        days: days_from_civil(b.year, b.month, b.day),
        hour: b.hour,
        minute: b.minute,
        second: &b.second,
        tz: b.tz,
    };
    instant_diff_admitted(XsdDatatype::DateTime, &a_inst, &b_inst, admit)
}

/// `op:subtract-dates`. Each date is treated as midnight in its own timezone before
/// subtracting (per F&O); see `instant_diff` for the timezone-mixing rule.
pub fn subtract_dates(a: &Date, b: &Date) -> Result<Duration, XsdError> {
    subtract_dates_admitted(a, b, &mut |_| Ok(()))
}

/// Subtract dates with staged native admission.
/// # Errors
/// Returns indeterminate timezone mix before allocation and typed storage refusal.
pub fn subtract_dates_admitted(
    a: &Date,
    b: &Date,
    admit: &mut impl FnMut(
        crate::exact::cost::NumericOperationLayout,
    ) -> Result<(), crate::bigint::LimbScratchError>,
) -> Result<Duration, XsdError> {
    let zero = Decimal::from_parts(0, 0);
    let a_inst = Instant {
        days: days_from_civil(a.year, a.month, a.day),
        hour: 0,
        minute: 0,
        second: &zero,
        tz: a.tz,
    };
    let b_inst = Instant {
        days: days_from_civil(b.year, b.month, b.day),
        hour: 0,
        minute: 0,
        second: &zero,
        tz: b.tz,
    };
    instant_diff_admitted(XsdDatatype::Date, &a_inst, &b_inst, admit)
}

/// `op:subtract-times`. Both times are referred to the same (arbitrary, cancelling)
/// reference date; see `instant_diff` for the timezone-mixing rule.
pub fn subtract_times(a: &Time, b: &Time) -> Result<Duration, XsdError> {
    subtract_times_admitted(a, b, &mut |_| Ok(()))
}

/// Subtract times with borrowed seconds and staged native admission.
/// # Errors
/// Returns indeterminate timezone mix before allocation and typed storage refusal.
pub fn subtract_times_admitted(
    a: &Time,
    b: &Time,
    admit: &mut impl FnMut(
        crate::exact::cost::NumericOperationLayout,
    ) -> Result<(), crate::bigint::LimbScratchError>,
) -> Result<Duration, XsdError> {
    let a_inst = Instant {
        days: 0,
        hour: a.hour,
        minute: a.minute,
        second: &a.second,
        tz: a.tz,
    };
    let b_inst = Instant {
        days: 0,
        hour: b.hour,
        minute: b.minute,
        second: &b.second,
        tz: b.tz,
    };
    instant_diff_admitted(XsdDatatype::Time, &a_inst, &b_inst, admit)
}

// ── Duration arithmetic (XPath F&O §8.4, extended to the general xsd:duration) ───

/// The result datatype for `a OP b` over the duration group: syntactic on the
/// operands' own *declared* tags, never on their computed (months, seconds)
/// components — `dayTimeDuration` iff both operands declare it, `yearMonthDuration`
/// iff both do, else the general `xsd:duration`. This is a plain `match`, the same
/// idiom the private `Shape` enum's doc requires of it: durations do not carry a total order over
/// tags for `Ord`/`max` to invent one from.
///
/// The join is a semilattice operation (associative, commutative, idempotent), so a
/// fold over many operands — a `SUM` or `AVG` over durations — joins the tags one step
/// at a time with this same function and reaches the tag the operators would give.
#[must_use]
pub const fn duration_result_datatype(a: XsdDatatype, b: XsdDatatype) -> XsdDatatype {
    match (a, b) {
        (XsdDatatype::YearMonthDuration, XsdDatatype::YearMonthDuration) => {
            XsdDatatype::YearMonthDuration
        }
        (XsdDatatype::DayTimeDuration, XsdDatatype::DayTimeDuration) => {
            XsdDatatype::DayTimeDuration
        }
        _ => XsdDatatype::Duration,
    }
}

/// `op:add-yearMonthDurations` / `op:add-dayTimeDurations`, extended to accept any
/// `xsd:duration` operand: PurRDF follows RDF4J's permissiveness here rather than
/// F&O's restriction to the two named subtypes (F&O's (months, seconds) pair for
/// the general tag is not a mixing of incompatible units — it is exactly this
/// module's own `D = Y ⊕ T` direct sum). Componentwise checked addition through
/// `Duration::new`, so a mixed-sign result is refused at construction regardless
/// of which operator produced it — see `Duration::new`'s own doc for why the
/// guard cannot live in either operator alone. See `duration_result_datatype` for
/// the result's tag.
///
/// # Examples
///
/// ```
/// use purrdf_xsd::XsdDatatype;
/// use purrdf_xsd::temporal::{add_durations, parse_duration};
///
/// let a = parse_duration(XsdDatatype::YearMonthDuration, "P1Y").unwrap();
/// let b = parse_duration(XsdDatatype::DayTimeDuration, "PT1H").unwrap();
/// let sum = add_durations(&a, &b).unwrap();
/// assert_eq!(sum.canonical_lexical(), "P1YT1H");
/// assert_eq!(sum.datatype(), XsdDatatype::Duration);
/// ```
pub fn add_durations(a: &Duration, b: &Duration) -> Result<Duration, XsdError> {
    add_durations_admitted(a, b, &mut |_| Ok(()))
}

/// Add duration components with admission before exact seconds allocation.
/// # Errors
/// Returns the original value error or a typed storage refusal.
pub fn add_durations_admitted(
    a: &Duration,
    b: &Duration,
    admit: &mut impl FnMut(
        crate::exact::cost::NumericOperationLayout,
    ) -> Result<(), crate::bigint::LimbScratchError>,
) -> Result<Duration, XsdError> {
    let datatype = duration_result_datatype(a.datatype, b.datatype);
    let months = a
        .months
        .checked_add(b.months)
        .ok_or_else(|| arith_overflow(datatype, "duration addition overflow (months)"))?;
    let seconds = a
        .seconds
        .try_add_admitted(&b.seconds, admit)
        .map_err(XsdError::Storage)?;
    Duration::new(months, seconds, datatype)
}

/// `op:subtract-yearMonthDurations` / `op:subtract-dayTimeDurations`, extended the
/// same way as [`add_durations`]. Expressed as negate-then-add through
/// [`negate_duration`] rather than its own componentwise pass, matching this
/// module's negate-then-add idiom for calendar subtraction.
///
/// # Examples
///
/// ```
/// use purrdf_xsd::XsdDatatype;
/// use purrdf_xsd::temporal::{subtract_durations, parse_duration};
///
/// let a = parse_duration(XsdDatatype::YearMonthDuration, "P1Y").unwrap();
/// let b = parse_duration(XsdDatatype::YearMonthDuration, "P1Y").unwrap();
/// let diff = subtract_durations(&a, &b).unwrap();
/// // Zero canonicalizes per the operand subtype ("P0M", not "PT0S").
/// assert_eq!(diff.canonical_lexical(), "P0M");
/// assert_eq!(diff.datatype(), XsdDatatype::YearMonthDuration);
/// ```
pub fn subtract_durations(a: &Duration, b: &Duration) -> Result<Duration, XsdError> {
    subtract_durations_admitted(a, b, &mut |_| Ok(()))
}

/// Subtract duration components with admission before exact seconds allocation.
/// # Errors
/// Returns the original value error or a typed storage refusal.
pub fn subtract_durations_admitted(
    a: &Duration,
    b: &Duration,
    admit: &mut impl FnMut(
        crate::exact::cost::NumericOperationLayout,
    ) -> Result<(), crate::bigint::LimbScratchError>,
) -> Result<Duration, XsdError> {
    let datatype = duration_result_datatype(a.datatype, b.datatype);
    let negated_months = b
        .months
        .checked_neg()
        .ok_or_else(|| arith_overflow(b.datatype, "duration negation overflow"))?;
    let months = a
        .months
        .checked_add(negated_months)
        .ok_or_else(|| arith_overflow(datatype, "duration addition overflow (months)"))?;
    let seconds = a
        .seconds
        .try_sub_admitted(&b.seconds, admit)
        .map_err(XsdError::Storage)?;
    Duration::new(months, seconds, datatype)
}

/// `op:multiply-yearMonthDuration` / `op:multiply-dayTimeDuration`, extended with a
/// general-`xsd:duration` arm that scales BOTH components, preserving the
/// operand's declared tag. `factor` is a `Decimal` rather than F&O's `xs:double`:
/// this crate keeps its stored values exact (no floats), so the multiplication
/// stays exact too. Months results are always rounded to the nearest whole month,
/// ties toward positive infinity (`round_decimal_to_i64`, matching `fn:round`,
/// since months cannot be fractional) — this is a deliberate, documented
/// non-inverse: `(d ÷ 2) × 2` need not equal `d` for an odd month count.
pub fn multiply_duration(dur: &Duration, factor: &Decimal) -> Result<Duration, XsdError> {
    multiply_duration_parts_admitted(dur, factor.unscaled(), factor.scale(), &mut |_| Ok(()))
}

fn round_month_product_admitted(
    datatype: XsdDatatype,
    product: &Decimal,
    admit: &mut impl FnMut(
        crate::exact::cost::NumericOperationLayout,
    ) -> Result<(), crate::bigint::LimbScratchError>,
) -> Result<i64, XsdError> {
    use crate::bigint::LimbScratchError::SizeOverflow;
    let live =
        usize::try_from(product.heap_bytes()).map_err(|_| XsdError::Storage(SizeOverflow))?;
    let rounded = product
        .try_round_admitted(0, crate::exact::Rounding::HalfCeiling, &mut |layout| {
            admit(layout.with_live(live)?)
        })
        .map_err(XsdError::Storage)?;
    rounded
        .unscaled()
        .to_i64()
        .map_err(|_| arith_overflow(datatype, "duration months overflow"))
}

fn multiply_months_admitted(
    dur: &Duration,
    coefficient: &Integer,
    scale: u32,
    admit: &mut impl FnMut(
        crate::exact::cost::NumericOperationLayout,
    ) -> Result<(), crate::bigint::LimbScratchError>,
) -> Result<Decimal, XsdError> {
    Decimal::try_mul_parts_admitted(
        &Integer::from_i128(i128::from(dur.months)),
        0,
        coefficient,
        scale,
        admit,
    )
    .map_err(|error| match error {
        crate::exact::ExactOperationError::Value(_) => {
            arith_overflow(dur.datatype, "duration multiplication overflow (months)")
        }
        crate::exact::ExactOperationError::Storage(cause) => XsdError::Storage(cause),
    })
}

/// Scale a duration from borrowed exact coefficient/scale parts, admitting each
/// native destination while the source values remain live.
/// # Errors
/// Distinguishes value-space overflow from physical storage refusal.
pub fn multiply_duration_parts_admitted(
    dur: &Duration,
    coefficient: &Integer,
    scale: u32,
    admit: &mut impl FnMut(
        crate::exact::cost::NumericOperationLayout,
    ) -> Result<(), crate::bigint::LimbScratchError>,
) -> Result<Duration, XsdError> {
    match dur.datatype {
        XsdDatatype::YearMonthDuration => {
            let product = multiply_months_admitted(dur, coefficient, scale, admit)?;
            let months = round_month_product_admitted(dur.datatype, &product, admit)?;
            Duration::new(months, Decimal::from_parts(0, 0), dur.datatype)
        }
        XsdDatatype::DayTimeDuration => {
            let seconds = Decimal::try_mul_parts_admitted(
                dur.seconds.unscaled(),
                dur.seconds.scale(),
                coefficient,
                scale,
                admit,
            )
            .map_err(|error| match error {
                crate::exact::ExactOperationError::Value(_) => {
                    arith_overflow(dur.datatype, "dayTimeDuration multiplication overflow")
                }
                crate::exact::ExactOperationError::Storage(cause) => XsdError::Storage(cause),
            })?;
            Duration::new(0, seconds, dur.datatype)
        }
        _ => {
            let months = {
                let product = multiply_months_admitted(dur, coefficient, scale, admit)?;
                round_month_product_admitted(dur.datatype, &product, admit)?
            };
            let seconds = Decimal::try_mul_parts_admitted(
                dur.seconds.unscaled(),
                dur.seconds.scale(),
                coefficient,
                scale,
                admit,
            )
            .map_err(|error| match error {
                crate::exact::ExactOperationError::Value(_) => {
                    arith_overflow(dur.datatype, "duration multiplication overflow (seconds)")
                }
                crate::exact::ExactOperationError::Storage(cause) => XsdError::Storage(cause),
            })?;
            Duration::new(months, seconds, dur.datatype)
        }
    }
}

/// `op:divide-yearMonthDuration` / `op:divide-dayTimeDuration`, extended with a
/// general-`xsd:duration` arm that scales BOTH components (see
/// [`multiply_duration`], whose months-rounding rule and non-inverse note apply
/// identically here). `divisor` is a `Decimal` for the same exactness reason as
/// [`multiply_duration`]; a zero divisor is `Err(DivisionByZero)`.
pub fn divide_duration(dur: &Duration, divisor: &Decimal) -> Result<Duration, XsdError> {
    divide_duration_parts_admitted(dur, divisor.unscaled(), divisor.scale(), &mut |_| Ok(()))
}

fn divide_parts_admitted(
    left: &Integer,
    left_scale: u32,
    right: &Integer,
    right_scale: u32,
    admit: &mut impl FnMut(
        crate::exact::cost::NumericOperationLayout,
    ) -> Result<(), crate::bigint::LimbScratchError>,
) -> Result<Decimal, XsdError> {
    Decimal::try_div_parts_admitted(
        left,
        left_scale,
        right,
        right_scale,
        crate::exact::DivisionPolicy::xsd_default(),
        admit,
    )
    .map_err(|error| match error {
        crate::exact::ExactOperationError::Value(crate::exact::ExactError::DivisionByZero) => {
            XsdError::DivisionByZero {
                datatype: XsdDatatype::Decimal,
            }
        }
        crate::exact::ExactOperationError::Value(other) => XsdError::Exact(other),
        crate::exact::ExactOperationError::Storage(cause) => XsdError::Storage(cause),
    })
}

/// Scale a duration by borrowed exact divisor parts under the established
/// default exact-or-18 policy, with admission before native allocation.
/// # Errors
/// Keeps division-by-zero, precision, and storage causes distinct.
pub fn divide_duration_parts_admitted(
    dur: &Duration,
    divisor: &Integer,
    divisor_scale: u32,
    admit: &mut impl FnMut(
        crate::exact::cost::NumericOperationLayout,
    ) -> Result<(), crate::bigint::LimbScratchError>,
) -> Result<Duration, XsdError> {
    if divisor.is_zero() {
        return Err(XsdError::DivisionByZero {
            datatype: dur.datatype,
        });
    }
    match dur.datatype {
        XsdDatatype::YearMonthDuration => {
            let quotient = divide_parts_admitted(
                &Integer::from_i128(i128::from(dur.months)),
                0,
                divisor,
                divisor_scale,
                admit,
            )?;
            let months = round_month_product_admitted(dur.datatype, &quotient, admit)?;
            Duration::new(months, Decimal::from_parts(0, 0), dur.datatype)
        }
        XsdDatatype::DayTimeDuration => {
            let seconds = divide_parts_admitted(
                dur.seconds.unscaled(),
                dur.seconds.scale(),
                divisor,
                divisor_scale,
                admit,
            )?;
            Duration::new(0, seconds, dur.datatype)
        }
        _ => {
            let months = {
                let quotient = divide_parts_admitted(
                    &Integer::from_i128(i128::from(dur.months)),
                    0,
                    divisor,
                    divisor_scale,
                    admit,
                )?;
                round_month_product_admitted(dur.datatype, &quotient, admit)?
            };
            let seconds = divide_parts_admitted(
                dur.seconds.unscaled(),
                dur.seconds.scale(),
                divisor,
                divisor_scale,
                admit,
            )?;
            Duration::new(months, seconds, dur.datatype)
        }
    }
}

/// Divide one `xsd:duration` by another, by VALUE commensurability rather than by
/// declared tag — the distinction [`divide_year_month_durations`] and
/// [`divide_day_time_durations`] do not need to make, since they each gate on a
/// single named subtype. Two durations are commensurable, and their ratio a plain
/// `xs:decimal`, iff they occupy the same summand of `D = Y ⊕ T` (`Shape`):
/// both `Shape::Months`-shaped, or both `Shape::Seconds`-shaped. A
/// `Shape::Zero` dividend is compatible with either summand — it is the point
/// where the two meet — so `0 ÷ nonzero` always succeeds with a ratio of `0`.
/// A `Shape::Zero` divisor is `Err(DivisionByZero)`, checked first so it takes
/// priority over a `Shape::Zero` dividend. An incommensurable pair (e.g. a
/// `Shape::Months` dividend against a `Shape::Seconds` divisor, or either operand
/// `Shape::Mixed`) reports `XsdError::Indeterminate` with the reason
/// `"incommensurable duration operands"` — the operand *types* are both
/// `xsd:duration`, so a type error would misclassify this; the under-
/// determination arises from the *values*, which is exactly what
/// `XsdError::Indeterminate` exists to name.
///
/// # Examples
///
/// ```
/// use purrdf_xsd::XsdDatatype;
/// use purrdf_xsd::temporal::{divide_durations, parse_duration};
///
/// // Cross-tag but value-commensurable: both are purely seconds-shaped.
/// let thirty_days = parse_duration(XsdDatatype::Duration, "P30D").unwrap();
/// let one_day = parse_duration(XsdDatatype::DayTimeDuration, "P1D").unwrap();
/// assert_eq!(
///     divide_durations(&thirty_days, &one_day).unwrap().canonical_lexical(),
///     "30"
/// );
///
/// // Same tag but value-incommensurable: months vs. seconds.
/// let one_year = parse_duration(XsdDatatype::Duration, "P1Y").unwrap();
/// assert!(divide_durations(&one_year, &one_day).is_err());
/// ```
pub fn divide_durations(a: &Duration, b: &Duration) -> Result<Decimal, XsdError> {
    divide_durations_admitted(a, b, &mut |_| Ok(()))
}

/// Divide commensurable duration values with staged exact admission.
/// # Errors
/// Retains the established value-shape and default precision refusals.
pub fn divide_durations_admitted(
    a: &Duration,
    b: &Duration,
    admit: &mut impl FnMut(
        crate::exact::cost::NumericOperationLayout,
    ) -> Result<(), crate::bigint::LimbScratchError>,
) -> Result<Decimal, XsdError> {
    match (a.shape(), b.shape()) {
        (_, Shape::Zero) => Err(XsdError::DivisionByZero {
            datatype: a.datatype,
        }),
        (Shape::Zero, _) => Ok(Decimal::from_parts(0, 0)),
        (Shape::Months, Shape::Months) => divide_parts_admitted(
            &Integer::from_i128(i128::from(a.months)),
            0,
            &Integer::from_i128(i128::from(b.months)),
            0,
            admit,
        ),
        (Shape::Seconds, Shape::Seconds) => divide_parts_admitted(
            a.seconds.unscaled(),
            a.seconds.scale(),
            b.seconds.unscaled(),
            b.seconds.scale(),
            admit,
        ),
        (Shape::Months | Shape::Seconds | Shape::Mixed, _) => Err(XsdError::Indeterminate {
            reason: "incommensurable duration operands",
        }),
    }
}

/// `op:divide-yearMonthDuration-by-yearMonthDuration` → `xs:decimal`.
pub fn divide_year_month_durations(a: &Duration, b: &Duration) -> Result<Decimal, XsdError> {
    require_year_month_duration(a)?;
    require_year_month_duration(b)?;
    if b.months == 0 {
        return Err(XsdError::DivisionByZero {
            datatype: XsdDatatype::YearMonthDuration,
        });
    }
    divide_decimal_exact(
        &Decimal::from_parts(i128::from(a.months), 0),
        &Decimal::from_parts(i128::from(b.months), 0),
    )
}

/// `op:divide-dayTimeDuration-by-dayTimeDuration` → `xs:decimal`.
pub fn divide_day_time_durations(a: &Duration, b: &Duration) -> Result<Decimal, XsdError> {
    require_day_time_duration(a)?;
    require_day_time_duration(b)?;
    if b.seconds.is_zero() {
        return Err(XsdError::DivisionByZero {
            datatype: XsdDatatype::DayTimeDuration,
        });
    }
    divide_decimal_exact(&a.seconds, &b.seconds)
}

// ── Canonical lexical mapping ────────────────────────────────────────────────────

struct YearText(i64);
impl core::fmt::Display for YearText {
    fn fmt(&self, out: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        if self.0 < 0 {
            write!(out, "-{:04}", self.0.unsigned_abs())
        } else {
            write!(out, "{:04}", self.0)
        }
    }
}

#[cfg(test)]
fn fmt_year(year: i64) -> String {
    YearText(year).to_string()
}

struct TimezoneText(Option<i32>);
impl core::fmt::Display for TimezoneText {
    fn fmt(&self, out: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self.0 {
            None => Ok(()),
            Some(0) => out.write_str("Z"),
            Some(offset) => {
                let sign = if offset < 0 { '-' } else { '+' };
                let absolute = offset.unsigned_abs();
                write!(out, "{sign}{:02}:{:02}", absolute / 60, absolute % 60)
            }
        }
    }
}

/// A prepared decimal second coefficient is scanned as ASCII digits. Long
/// division by the fixed seconds-per-day constant keeps only a one-day
/// remainder; no unadmitted exact integer quotient is constructed.
#[derive(Default)]
struct DurationSecondSummary {
    remainder: u32,
    has_days: bool,
    in_fraction: bool,
    has_fraction: bool,
}

impl core::fmt::Write for DurationSecondSummary {
    fn write_str(&mut self, text: &str) -> core::fmt::Result {
        for byte in text.bytes() {
            match byte {
                b'-' => {}
                b'.' => self.in_fraction = true,
                b'0'..=b'9' if self.in_fraction => self.has_fraction |= byte != b'0',
                b'0'..=b'9' => {
                    let next = self.remainder * 10 + u32::from(byte - b'0');
                    self.has_days |= next >= 86_400;
                    self.remainder = next % 86_400;
                }
                _ => return Err(core::fmt::Error),
            }
        }
        Ok(())
    }
}

struct DurationDayWriter<'a, 'b> {
    out: &'a mut core::fmt::Formatter<'b>,
    remainder: u32,
    started: bool,
    in_fraction: bool,
}

impl core::fmt::Write for DurationDayWriter<'_, '_> {
    fn write_str(&mut self, text: &str) -> core::fmt::Result {
        for byte in text.bytes() {
            match byte {
                b'-' => {}
                b'.' => self.in_fraction = true,
                b'0'..=b'9' if self.in_fraction => {}
                b'0'..=b'9' => {
                    let next = self.remainder * 10 + u32::from(byte - b'0');
                    let digit = u8::try_from(next / 86_400).map_err(|_| core::fmt::Error)?;
                    self.remainder = next % 86_400;
                    if digit != 0 || self.started {
                        self.started = true;
                        core::fmt::Write::write_char(self.out, char::from(b'0' + digit))?;
                    }
                }
                _ => return Err(core::fmt::Error),
            }
        }
        Ok(())
    }
}

struct DurationFractionWriter<'a, 'b> {
    out: &'a mut core::fmt::Formatter<'b>,
    in_fraction: bool,
}

impl core::fmt::Write for DurationFractionWriter<'_, '_> {
    fn write_str(&mut self, text: &str) -> core::fmt::Result {
        if self.in_fraction {
            return self.out.write_str(text);
        }
        if let Some(point) = text.find('.') {
            self.in_fraction = true;
            self.out.write_str(&text[point..])?;
        }
        Ok(())
    }
}

/// Borrowed duration fields and prepared decimal groups. Rendering visits the
/// groups a bounded number of times without further heap intermediates.
#[derive(Debug)]
pub struct PreparedDurationText<'a> {
    source: &'a Duration,
    seconds: crate::exact::PreparedDecimalText,
}

impl PreparedDurationText<'_> {
    /// Surviving decimal-group capacity held by this prepared text.
    #[must_use]
    pub fn temporary_bytes(&self) -> usize {
        self.seconds.temporary_bytes()
    }
}

impl core::fmt::Display for PreparedDurationText<'_> {
    fn fmt(&self, out: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let mut summary = DurationSecondSummary::default();
        self.seconds.write_fmt(&mut summary)?;
        let source = self.source;
        if source.months < 0 || source.seconds.is_negative() {
            out.write_str("-")?;
        }
        out.write_str("P")?;
        let months = source.months.unsigned_abs();
        let years = months / 12;
        let rem_months = months % 12;
        if years > 0 {
            write!(out, "{years}Y")?;
        }
        if rem_months > 0 {
            write!(out, "{rem_months}M")?;
        }
        if summary.has_days {
            self.seconds.write_fmt(&mut DurationDayWriter {
                out,
                remainder: 0,
                started: false,
                in_fraction: false,
            })?;
            out.write_str("D")?;
        }
        let hours = summary.remainder / 3600;
        let minutes = (summary.remainder % 3600) / 60;
        let seconds = summary.remainder % 60;
        if hours > 0 || minutes > 0 || seconds > 0 || summary.has_fraction {
            out.write_str("T")?;
            if hours > 0 {
                write!(out, "{hours}H")?;
            }
            if minutes > 0 {
                write!(out, "{minutes}M")?;
            }
            if seconds > 0 || summary.has_fraction {
                write!(out, "{seconds}")?;
                if summary.has_fraction {
                    self.seconds.write_fmt(&mut DurationFractionWriter {
                        out,
                        in_fraction: false,
                    })?;
                }
                out.write_str("S")?;
            }
        }
        if source.months == 0 && source.seconds.is_zero() {
            out.write_str(if source.datatype == XsdDatatype::YearMonthDuration {
                "0M"
            } else {
                "T0S"
            })?;
        }
        Ok(())
    }
}

/// Prepare duration canonical text under the caller's native scratch
/// admission, without creating a wide integer quotient or fractional copy.
/// # Errors
/// Returns physical admission or allocation refusal before group conversion.
pub fn prepare_duration_text<'a>(
    source: &'a Duration,
    admit: &mut impl FnMut(
        crate::exact::cost::NumericOperationLayout,
    ) -> Result<(), crate::bigint::LimbScratchError>,
) -> Result<PreparedDurationText<'a>, crate::bigint::LimbScratchError> {
    let layout = source.seconds.render_layout()?;
    admit(crate::exact::cost::NumericOperationLayout::bytes(
        layout.temporary_bytes(),
        0,
    )?)?;
    let seconds = source.seconds.prepare_text()?;
    Ok(PreparedDurationText { source, seconds })
}

struct PreparedSecondsText<'a>(&'a crate::exact::PreparedDecimalText);
impl core::fmt::Display for PreparedSecondsText<'_> {
    fn fmt(&self, out: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        if self.0.integer_digits() < 2 {
            out.write_str("0")?;
        }
        self.0.write_fmt(out)
    }
}

#[derive(Debug)]
enum CalendarTextSource<'a> {
    DateTime(&'a DateTime),
    Time(&'a Time),
}

/// Borrowed calendar fields with the sole decimal renderer's prepared groups.
/// The caller keeps the group's original physical admission alive until the
/// final lexical destination has been constructed.
#[derive(Debug)]
pub struct PreparedCalendarText<'a> {
    source: CalendarTextSource<'a>,
    second: crate::exact::PreparedDecimalText,
}

impl PreparedCalendarText<'_> {
    /// Surviving decimal-group capacity held by this prepared text.
    #[must_use]
    pub fn temporary_bytes(&self) -> usize {
        self.second.temporary_bytes()
    }
}

impl core::fmt::Display for PreparedCalendarText<'_> {
    fn fmt(&self, out: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let second = PreparedSecondsText(&self.second);
        match self.source {
            CalendarTextSource::DateTime(value) => write!(
                out,
                "{}-{:02}-{:02}T{:02}:{:02}:{second}{}",
                YearText(value.year),
                value.month,
                value.day,
                value.hour,
                value.minute,
                TimezoneText(value.tz),
            ),
            CalendarTextSource::Time(value) => write!(
                out,
                "{:02}:{:02}:{second}{}",
                value.hour,
                value.minute,
                TimezoneText(value.tz),
            ),
        }
    }
}

/// Prepare dateTime/time canonical text under the caller's native scratch
/// admission. Other temporal forms have no decimal seconds group here.
/// # Errors
/// Returns physical admission or allocation refusal before group conversion.
pub fn prepare_calendar_text<'a>(
    value: &'a XsdValue,
    admit: &mut impl FnMut(
        crate::exact::cost::NumericOperationLayout,
    ) -> Result<(), crate::bigint::LimbScratchError>,
) -> Result<Option<PreparedCalendarText<'a>>, crate::bigint::LimbScratchError> {
    let (source, second) = match value {
        XsdValue::DateTime(value) => (CalendarTextSource::DateTime(value), &value.second),
        XsdValue::Time(value) => (CalendarTextSource::Time(value), &value.second),
        _ => return Ok(None),
    };
    let layout = second.render_layout()?;
    admit(crate::exact::cost::NumericOperationLayout::bytes(
        layout.temporary_bytes(),
        0,
    )?)?;
    let second = second.prepare_text()?;
    Ok(Some(PreparedCalendarText { source, second }))
}

impl core::fmt::Display for DateTime {
    fn fmt(&self, out: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let second = self.second.prepare_text().map_err(|_| core::fmt::Error)?;
        PreparedCalendarText {
            source: CalendarTextSource::DateTime(self),
            second,
        }
        .fmt(out)
    }
}
impl core::fmt::Display for Date {
    fn fmt(&self, out: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            out,
            "{}-{:02}-{:02}{}",
            YearText(self.year),
            self.month,
            self.day,
            TimezoneText(self.tz)
        )
    }
}
impl core::fmt::Display for Time {
    fn fmt(&self, out: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let second = self.second.prepare_text().map_err(|_| core::fmt::Error)?;
        PreparedCalendarText {
            source: CalendarTextSource::Time(self),
            second,
        }
        .fmt(out)
    }
}
impl core::fmt::Display for Gregorian {
    fn fmt(&self, out: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let timezone = TimezoneText(self.tz);
        match self.datatype {
            XsdDatatype::GYear => write!(out, "{}{timezone}", YearText(self.year.unwrap_or(0))),
            XsdDatatype::GMonth => write!(out, "--{:02}{timezone}", self.month.unwrap_or(1)),
            XsdDatatype::GDay => write!(out, "---{:02}{timezone}", self.day.unwrap_or(1)),
            XsdDatatype::GYearMonth => write!(
                out,
                "{}-{:02}{timezone}",
                YearText(self.year.unwrap_or(0)),
                self.month.unwrap_or(1)
            ),
            XsdDatatype::GMonthDay => write!(
                out,
                "--{:02}-{:02}{timezone}",
                self.month.unwrap_or(1),
                self.day.unwrap_or(1)
            ),
            _ => Ok(()), // The existing resident canonical law for an invalid tag.
        }
    }
}

impl DateTime {
    /// The civil date in the value space, with lexical end-of-day normalized.
    const fn civil_date(&self) -> (i128, u8, u8) {
        if self.hour == 24 {
            civil_from_days(days_from_civil(self.year, self.month, self.day) + 1)
        } else {
            (self.year as i128, self.month, self.day)
        }
    }

    /// Whether calendar fields, exact normalized seconds and declared timezone agree.
    /// This compares the retained representation without allocation. Equal instants
    /// with different timezone offsets can have different representations.
    #[must_use]
    pub fn same_representation(&self, other: &Self) -> bool {
        self.year == other.year
            && self.month == other.month
            && self.day == other.day
            && self.hour == other.hour
            && self.minute == other.minute
            && self.second == other.second
            && self.tz == other.tz
    }

    /// Content identity of the exact calendar and timezone representation.
    ///
    /// Equal normalized seconds share an identity. Equal instants with different
    /// declared offsets remain distinct, as their RDF lexical values differ.
    /// Reads the original coefficient limbs without formatting or allocation.
    #[must_use]
    pub fn representation_identity(&self) -> purrdf_hash::hex::Digest32 {
        const REPRESENTATION: purrdf_hash::Domain =
            purrdf_hash::Domain::new(b"purrdf-xsd/date-time-representation/v1");
        let mut digest = purrdf_hash::blake3::Streaming::<1024>::new();
        digest.update(REPRESENTATION.as_bytes());
        digest.update(&self.year.to_le_bytes());
        digest.update(&[self.month, self.day, self.hour, self.minute]);
        digest.update(&self.second.scale().to_le_bytes());
        let coefficient = self.second.unscaled().bigint_operand();
        digest.update(&coefficient.signum().to_le_bytes());
        digest.update(&(coefficient.limbs().len() as u64).to_le_bytes());
        for limb in coefficient.limbs() {
            digest.update(&limb.to_le_bytes());
        }
        match self.tz {
            Some(zone) => {
                digest.update(&[1]);
                digest.update(&zone.to_le_bytes());
            }
            None => {
                digest.update(&[0]);
            }
        }
        purrdf_hash::hex::Digest32::new(*digest.finalize().as_bytes())
    }

    /// Heap retained by the exact seconds component.
    #[must_use]
    pub fn owned_heap_bytes(&self) -> u64 {
        self.second.heap_bytes()
    }

    /// Copy exact fractional seconds into the original preparation account.
    /// Calendar fields and the declared timezone are preserved verbatim. Publish
    /// through [`Self::publish_detached`] before the value is shared.
    ///
    /// # Errors
    /// Preserves native admission, layout and allocator refusal.
    pub fn detached_with_memory<S: purrdf_lex::allocation::Admission + ?Sized>(
        &self,
        memory: &mut purrdf_lex::allocation::Memory<'_, S>,
    ) -> Result<Self, purrdf_lex::allocation::StorageError> {
        Ok(Self {
            year: self.year,
            month: self.month,
            day: self.day,
            hour: self.hour,
            minute: self.minute,
            second: self.second.detached_with_memory(memory)?,
            tz: self.tz,
        })
    }

    /// Share the prepared seconds under their original immutable lease.
    /// Clones then retain that owner without copying the limb buffer.
    ///
    /// # Errors
    /// Returns native shared-control refusal before exposing an unowned value.
    pub fn publish_detached(
        &mut self,
        original: &purrdf_lex::allocation::SharedOwned<()>,
    ) -> Result<(), purrdf_lex::allocation::StorageError> {
        self.second.publish_detached(original)
    }
    /// XSD canonical lexical form.
    #[must_use]
    pub fn canonical_lexical(&self) -> String {
        self.to_string()
    }

    /// Gregorian year component.
    #[must_use]
    pub fn year(&self) -> i64 {
        self.year
    }

    /// Gregorian month component (1–12).
    #[must_use]
    pub fn month(&self) -> u8 {
        self.month
    }

    /// Gregorian day component (1–31).
    #[must_use]
    pub fn day(&self) -> u8 {
        self.day
    }

    /// Hour component (0–24).
    #[must_use]
    pub fn hour(&self) -> u8 {
        self.hour
    }

    /// Minute component (0–59).
    #[must_use]
    pub fn minute(&self) -> u8 {
        self.minute
    }

    /// Second component as a Decimal.
    #[must_use]
    pub fn second(&self) -> Decimal {
        self.second.clone()
    }

    /// Borrow exact seconds without copying a wide coefficient.
    #[must_use]
    pub const fn second_ref(&self) -> &Decimal {
        &self.second
    }

    /// Timezone offset in minutes; None = no timezone.
    #[must_use]
    pub fn timezone_minutes(&self) -> Option<i64> {
        self.tz.map(i64::from)
    }
}

impl Date {
    /// XSD canonical lexical form.
    #[must_use]
    pub fn canonical_lexical(&self) -> String {
        self.to_string()
    }

    /// Gregorian year component.
    #[must_use]
    pub fn year(&self) -> i64 {
        self.year
    }

    /// Gregorian month component (1–12).
    #[must_use]
    pub fn month(&self) -> u8 {
        self.month
    }

    /// Gregorian day component (1–31).
    #[must_use]
    pub fn day(&self) -> u8 {
        self.day
    }

    /// Timezone offset in minutes; None = no timezone.
    #[must_use]
    pub fn timezone_minutes(&self) -> Option<i64> {
        self.tz.map(i64::from)
    }
}

impl Time {
    /// Heap retained by the exact seconds component.
    #[must_use]
    pub fn owned_heap_bytes(&self) -> u64 {
        self.second.heap_bytes()
    }
    /// XSD canonical lexical form.
    #[must_use]
    pub fn canonical_lexical(&self) -> String {
        self.to_string()
    }

    /// Hour component (0–24).
    #[must_use]
    pub fn hour(&self) -> u8 {
        self.hour
    }

    /// Minute component (0–59).
    #[must_use]
    pub fn minute(&self) -> u8 {
        self.minute
    }

    /// Second component as a Decimal.
    #[must_use]
    pub fn second(&self) -> Decimal {
        self.second.clone()
    }

    /// Borrow exact seconds without copying a wide coefficient.
    #[must_use]
    pub const fn second_ref(&self) -> &Decimal {
        &self.second
    }

    /// Timezone offset in minutes; None = no timezone.
    #[must_use]
    pub fn timezone_minutes(&self) -> Option<i64> {
        self.tz.map(i64::from)
    }
}

impl Gregorian {
    /// XSD canonical lexical form.
    #[must_use]
    pub fn canonical_lexical(&self) -> String {
        self.to_string()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn calendar_casts_cover_the_defined_pairs_and_refuse_missing_fields() {
        use XsdDatatype as D;
        let sources = [
            (D::DateTime, "2024-02-29T13:14:15.125-05:30"),
            (D::Date, "2024-02-29-05:30"),
            (D::Time, "13:14:15.125-05:30"),
            (D::GYearMonth, "2024-02-05:30"),
            (D::GYear, "2024-05:30"),
            (D::GMonthDay, "--02-29-05:30"),
            (D::GDay, "---29-05:30"),
            (D::GMonth, "--02-05:30"),
        ];
        let conversions = [
            (D::Date, D::DateTime, "2024-02-29T00:00:00-05:30"),
            (D::DateTime, D::Date, "2024-02-29-05:30"),
            (D::DateTime, D::Time, "13:14:15.125-05:30"),
            (D::DateTime, D::GYearMonth, "2024-02-05:30"),
            (D::DateTime, D::GYear, "2024-05:30"),
            (D::DateTime, D::GMonthDay, "--02-29-05:30"),
            (D::DateTime, D::GDay, "---29-05:30"),
            (D::DateTime, D::GMonth, "--02-05:30"),
            (D::Date, D::GYearMonth, "2024-02-05:30"),
            (D::Date, D::GYear, "2024-05:30"),
            (D::Date, D::GMonthDay, "--02-29-05:30"),
            (D::Date, D::GDay, "---29-05:30"),
            (D::Date, D::GMonth, "--02-05:30"),
        ];
        for (source_type, lexical) in sources {
            let source = crate::parse(lexical, source_type).expect("calendar source");
            for (target, _) in sources {
                let expected = if source_type == target {
                    Some(lexical)
                } else {
                    conversions.iter().find_map(|&(from, to, answer)| {
                        (from == source_type && to == target).then_some(answer)
                    })
                };
                let actual = cast_calendar(&source, target).expect("bounded cast");
                assert_eq!(
                    actual.as_ref().map(XsdValue::canonical_lexical).as_deref(),
                    expected,
                    "{source_type:?} → {target:?}"
                );
                if let Some(actual) = actual {
                    assert_eq!(actual.datatype(), target);
                    assert!(crate::parse(&actual.canonical_lexical(), target).is_ok());
                }
            }
            assert!(cast_calendar(&source, D::String).unwrap().is_none());
        }
        let number = crate::parse("42", D::Integer).unwrap();
        assert!(cast_calendar(&number, D::Date).unwrap().is_none());
    }

    #[test]
    fn calendar_casts_keep_local_dates_timezones_and_normalize_end_of_day() {
        use XsdDatatype as D;
        for timezone in ["", "Z", "+14:00", "-14:00"] {
            let date = format!("2026-01-01{timezone}");
            let datetime =
                crate::parse(&format!("2026-01-01T00:30:00{timezone}"), D::DateTime).unwrap();
            assert_eq!(
                cast_calendar(&datetime, D::Date)
                    .unwrap()
                    .unwrap()
                    .canonical_lexical(),
                date
            );
            let date = crate::parse(&date, D::Date).unwrap();
            assert_eq!(
                cast_calendar(&date, D::DateTime)
                    .unwrap()
                    .unwrap()
                    .canonical_lexical(),
                format!("2026-01-01T00:00:00{timezone}")
            );
        }
        for (lexical, expected) in [
            ("2024-02-28T24:00:00Z", "2024-02-29Z"),
            ("2024-02-29T24:00:00Z", "2024-03-01Z"),
            ("2023-12-31T24:00:00-05:30", "2024-01-01-05:30"),
            ("-0001-12-31T24:00:00Z", "0000-01-01Z"),
        ] {
            let source = crate::parse(lexical, D::DateTime).unwrap();
            assert_eq!(
                cast_calendar(&source, D::Date)
                    .unwrap()
                    .unwrap()
                    .canonical_lexical(),
                expected
            );
            assert_eq!(
                cast_calendar(&source, D::Time)
                    .unwrap()
                    .unwrap()
                    .canonical_lexical(),
                if lexical.ends_with('Z') {
                    "00:00:00Z"
                } else {
                    "00:00:00-05:30"
                }
            );
        }
        let source = crate::parse("9223372036854775807-12-31T24:00:00Z", D::DateTime).unwrap();
        for target in [D::Date, D::GYear, D::GYearMonth] {
            assert!(matches!(
                cast_calendar(&source, target),
                Err(XsdError::OutOfRange { .. })
            ));
        }
        assert_eq!(
            cast_calendar(&source, D::GMonthDay)
                .unwrap()
                .unwrap()
                .canonical_lexical(),
            "--01-01Z"
        );
    }

    #[test]
    fn a_duration_tag_join_keeps_a_subtype_only_when_both_sides_declare_it() {
        use super::{XsdDatatype as D, duration_result_datatype as join};
        let tags = [D::Duration, D::YearMonthDuration, D::DayTimeDuration];
        for a in tags {
            for b in tags {
                let expected = if a == b { a } else { D::Duration };
                assert_eq!(join(a, b), expected, "{a:?} ⊔ {b:?}");
                assert_eq!(join(a, b), join(b, a), "commutative");
                for c in tags {
                    assert_eq!(join(join(a, b), c), join(a, join(b, c)), "associative");
                }
            }
        }
    }

    #[test]
    fn signed_or_short_temporal_fields_are_rejected() {
        for lexical in ["+2020-01-01", "2020-+1-01", "2020-01-+1", "-+202-01-01"] {
            assert!(parse_date(lexical).is_err(), "{lexical}");
        }
        for lexical in [
            "+1:00:00",
            "01:+1:00",
            "01:00:5",
            "01:00:005",
            "01:00:5.5",
            "01:00:00++1:00",
            "01:00:00+-1:00",
            "01:00:00+01:+5",
        ] {
            assert!(parse_time(lexical).is_err(), "{lexical}");
        }
        // The neighbouring valid forms still parse.
        for lexical in ["2020-01-01", "-0044-03-01", "0000-02-29-14:00"] {
            assert!(parse_date(lexical).is_ok(), "{lexical}");
        }
        for lexical in [
            "01:00:05",
            "01:00:05.5",
            "24:00:00",
            "01:00:00+01:30",
            "00:00:00Z",
        ] {
            assert!(parse_time(lexical).is_ok(), "{lexical}");
        }
    }

    /// A lexical form that is in the lexical space but too wide for this crate's
    /// representation — a year or month count past `i64` — is `OutOfRange`, never
    /// `InvalidLexical`, and only once the rest of the lexical has been checked:
    /// the same forms with a malformed field elsewhere stay `InvalidLexical`.
    #[test]
    fn a_too_wide_field_is_out_of_range_only_in_an_otherwise_valid_lexical() {
        let out_of_range = |result: Result<(), XsdError>, lexical: &str| {
            assert!(
                matches!(result, Err(XsdError::OutOfRange { .. })),
                "{lexical}: {result:?}"
            );
        };
        let invalid = |result: Result<(), XsdError>, lexical: &str| {
            assert!(
                matches!(result, Err(XsdError::InvalidLexical { .. })),
                "{lexical}: {result:?}"
            );
        };
        let wide_year = "123456789012345678904";
        out_of_range(
            parse_date(&format!("{wide_year}-02-29")).map(drop),
            "wide leap year",
        );
        out_of_range(
            parse_datetime(&format!("-{wide_year}-01-01T00:00:00Z")).map(drop),
            "wide year",
        );
        out_of_range(
            parse_gregorian(XsdDatatype::GYear, wide_year).map(drop),
            wide_year,
        );
        out_of_range(
            parse_gregorian(XsdDatatype::GYearMonth, &format!("{wide_year}-12")).map(drop),
            "wide gYearMonth",
        );
        assert_eq!(
            parse_time("12:00:00.1234567890123456789012345")
                .unwrap()
                .second()
                .canonical_lexical(),
            "0.1234567890123456789012345"
        );
        out_of_range(
            parse_duration(XsdDatatype::Duration, "P99999999999999999999Y").map(drop),
            "Y",
        );
        assert_eq!(
            parse_duration(XsdDatatype::Duration, "PT1.1234567890123456789012345S")
                .unwrap()
                .seconds()
                .canonical_lexical(),
            "1.1234567890123456789012345"
        );
        // The leap rule still reads a wide year (…00 is not a multiple of 400) and
        // every other field is still checked.
        invalid(
            parse_date("123456789012345678900-02-29").map(drop),
            "wide non-leap",
        );
        invalid(
            parse_datetime(&format!("{wide_year}-01-01T25:00:00")).map(drop),
            "hour",
        );
        invalid(
            parse_gregorian(XsdDatatype::GYearMonth, &format!("{wide_year}-13")).map(drop),
            "month",
        );
        invalid(
            parse_duration(XsdDatatype::Duration, "P99999999999999999999YX").map(drop),
            "X",
        );
        invalid(
            parse_time("24:00:00.0000000000000000000000001").map(drop),
            "24h",
        );
        // Trailing zeros preserve the same exact value.
        assert!(parse_time("24:00:00.0000000000000000000000000").is_ok());
        let long = parse_time("12:00:00.5000000000000000000000000").expect("trailing zeros");
        let short = parse_time("12:00:00.5").expect("half a second");
        assert_eq!(cmp_time(&long, &short), Some(Ordering::Equal));
    }

    /// `durationLexicalRep` (XSD 1.1 Part 2 §3.3.6.2): each designator at most once
    /// and in order, after a numeral; a fraction only on the seconds; a `T` only
    /// before a time field.
    #[test]
    fn a_duration_follows_the_lexical_grammar() {
        for refused in [
            "P",
            "PT",
            "P1YT",
            "P1D1Y",
            "P1Y1Y",
            "PT1S2S",
            "PT1M1H",
            "PT1.5M",
            "P1.5D",
            "PT.S",
            "PY",
            "P-1D",
            "1D",
            "P1H",
            "PT1D",
            "Pé1D",
            "PTé",
            "P1DT1HT1M",
        ] {
            assert!(
                matches!(
                    parse_duration(XsdDatatype::Duration, refused),
                    Err(XsdError::InvalidLexical { .. })
                ),
                "{refused:?}"
            );
        }
        for accepted in [
            "P1Y",
            "P1M",
            "P1D",
            "PT1H",
            "PT1M",
            "PT1S",
            "PT0S",
            "-P1Y2M3DT4H5M6.7S",
            "PT1.S",
            "PT.5S",
            "P1MT1M",
            "P0Y",
        ] {
            assert!(
                parse_duration(XsdDatatype::Duration, accepted).is_ok(),
                "{accepted:?}"
            );
        }
    }

    /// The timezone suffix is read off the last six bytes; when that offset falls
    /// inside a multi-byte character the lexical is refused, not a panic. The
    /// neighbouring ASCII forms with and without a timezone still parse.
    #[test]
    fn a_timezone_offset_inside_a_multibyte_character_is_refused_not_a_panic() {
        let refused = |result: Result<(), XsdError>, lexical: &str| {
            assert!(
                matches!(result, Err(XsdError::InvalidLexical { .. })),
                "{lexical}: {result:?}"
            );
        };
        for lexical in [
            "xé12345",
            "2001-01-01€12345",
            "2001-01-01é1234",
            "2001-01-01+é:00",
        ] {
            refused(parse_date(lexical).map(drop), lexical);
        }
        for lexical in ["01:00:00é12345", "01:00:00€12345"] {
            refused(parse_time(lexical).map(drop), lexical);
        }
        for lexical in ["2001-01-01T01:00:00é12345", "2001-01-01T01:00:00€12345"] {
            refused(parse_datetime(lexical).map(drop), lexical);
        }
        for (datatype, lexical) in [
            (XsdDatatype::GYear, "2001é12345"),
            (XsdDatatype::GYearMonth, "2001-01€12345"),
            (XsdDatatype::GMonth, "--01é1234"),
            (XsdDatatype::GDay, "---01€12345"),
            (XsdDatatype::GMonthDay, "--01-01é12345"),
        ] {
            refused(parse_gregorian(datatype, lexical).map(drop), lexical);
        }
        // The neighbouring valid forms still parse, with the timezone they spell.
        for (lexical, tz) in [
            ("2001-01-01+05:00", Some(300)),
            ("2001-01-01-14:00", Some(-840)),
            ("2001-01-01Z", Some(0)),
            ("2001-01-01", None),
        ] {
            assert_eq!(parse_date(lexical).map(|date| date.tz), Ok(tz), "{lexical}");
        }
        for lexical in ["01:00:00+05:00", "01:00:00Z", "01:00:00"] {
            assert!(parse_time(lexical).is_ok(), "{lexical}");
        }
        for lexical in ["2001-01-01T01:00:00+05:00", "2001-01-01T01:00:00"] {
            assert!(parse_datetime(lexical).is_ok(), "{lexical}");
        }
        for (datatype, lexical) in [
            (XsdDatatype::GYear, "2001+05:00"),
            (XsdDatatype::GYearMonth, "2001-01"),
            (XsdDatatype::GMonth, "--01Z"),
            (XsdDatatype::GDay, "---01-05:00"),
            (XsdDatatype::GMonthDay, "--01-01"),
        ] {
            assert!(parse_gregorian(datatype, lexical).is_ok(), "{lexical}");
        }
    }

    use super::*;

    #[test]
    fn duration_subtype_casts_discard_the_other_component() {
        let mixed = parse_duration(XsdDatatype::Duration, "P1Y1DT2S").unwrap();
        let ym = cast_duration_admitted(&mixed, XsdDatatype::YearMonthDuration, &mut |_| Ok(()))
            .unwrap()
            .unwrap();
        let dt = cast_duration_admitted(&mixed, XsdDatatype::DayTimeDuration, &mut |_| Ok(()))
            .unwrap()
            .unwrap();
        assert_eq!(ym.to_string(), "P1Y");
        assert_eq!(dt.to_string(), "P1DT2S");
        assert_eq!(
            cast_duration_admitted(&ym, XsdDatatype::DayTimeDuration, &mut |_| Ok(()))
                .unwrap()
                .unwrap()
                .to_string(),
            "PT0S"
        );
        assert_eq!(
            cast_duration_admitted(&dt, XsdDatatype::YearMonthDuration, &mut |_| Ok(()))
                .unwrap()
                .unwrap()
                .to_string(),
            "P0M"
        );
    }

    #[test]
    fn time_end_of_day_is_the_same_midnight_value() {
        for timezone in ["", "Z", "+05:30", "-03:00"] {
            let zero = parse_time(&format!("00:00:00{timezone}")).unwrap();
            for end in ["24:00:00", "24:00:00.00000000000000000000"] {
                let end = parse_time(&format!("{end}{timezone}")).unwrap();
                assert_eq!(end.hour(), 0);
                assert_eq!(end.to_string(), zero.to_string());
                assert_eq!(cmp_time(&end, &zero), Some(Ordering::Equal));
                let a = XsdValue::Time(end);
                let b = XsdValue::Time(zero.clone());
                assert_eq!(
                    crate::ops::value_cmp_admitted(&a, &b, &mut |_| Ok(())).unwrap(),
                    Some(Ordering::Equal),
                );
            }
        }
    }

    /// `MM` and `DD` are exactly two ASCII digits in `01..=12` and `01..=31`: the
    /// refusals at each edge, and the neighbouring valid field that still reads.
    #[test]
    fn two_digit_fields_refuse_outside_their_range_and_accept_its_edges() {
        let read = |field: &TwoDigitField, text: &str| {
            parse_two_digit_field(XsdDatatype::GMonth, "--00", text, field)
                .map_err(|error| error.into_owned("--00"))
        };
        for (field, low, high, above) in [
            (&MONTH_FIELD, "01", "12", "13"),
            (&DAY_FIELD, "01", "31", "32"),
        ] {
            assert_eq!(read(field, low), Ok(1));
            assert_eq!(read(field, high).map(u32::from), Ok(u32::from(field.max)));
            for refused in ["00", above, "99"] {
                assert!(
                    matches!(read(field, refused), Err(XsdError::InvalidLexical { reason, .. }) if reason == field.range),
                    "{refused}"
                );
            }
            for refused in ["1", "001", "+1", " 1", "1a", ""] {
                assert!(
                    matches!(read(field, refused), Err(XsdError::InvalidLexical { reason, .. }) if reason == field.width),
                    "{refused:?}"
                );
            }
        }
    }

    #[test]
    fn datetime_parse_canonical_roundtrip() {
        let dt = parse_datetime("2024-02-29T12:30:00Z").unwrap();
        assert_eq!(dt.canonical_lexical(), "2024-02-29T12:30:00Z");
        let dt = parse_datetime("2024-02-29T12:30:00.500-05:00").unwrap();
        assert_eq!(dt.canonical_lexical(), "2024-02-29T12:30:00.5-05:00");
        let dt = parse_datetime("-0044-03-15T12:00:00").unwrap();
        assert_eq!(dt.canonical_lexical(), "-0044-03-15T12:00:00");
    }

    #[test]
    fn datetime_ordering_with_timezones() {
        let a = parse_datetime("2024-01-01T00:00:00Z").unwrap();
        let b = parse_datetime("2024-01-01T01:00:00+01:00").unwrap(); // same instant
        assert_eq!(cmp_datetime(&a, &b), Some(Ordering::Equal));
        let c = parse_datetime("2024-01-01T00:00:01Z").unwrap();
        assert_eq!(cmp_datetime(&a, &c), Some(Ordering::Less));
    }

    #[test]
    fn datetime_indeterminate_when_one_lacks_timezone() {
        // No tz vs a tz'd value within the ±14h overlap → indeterminate.
        let no_tz = parse_datetime("2024-01-01T12:00:00").unwrap();
        let tzd = parse_datetime("2024-01-01T12:00:00Z").unwrap();
        assert_eq!(cmp_datetime(&no_tz, &tzd), None);
        // Far enough apart → determinate.
        let early = parse_datetime("2024-01-01T00:00:00").unwrap();
        let late_z = parse_datetime("2024-01-02T20:00:00Z").unwrap();
        assert_eq!(cmp_datetime(&early, &late_z), Some(Ordering::Less));
    }

    #[test]
    fn duration_partial_order() {
        let p1y = parse_duration(XsdDatatype::Duration, "P1Y").unwrap();
        let p13m = parse_duration(XsdDatatype::Duration, "P13M").unwrap();
        assert_eq!(cmp_duration(&p1y, &p13m), Some(Ordering::Less)); // 12mo < 13mo
        // P1M vs P30D: months differ one way, seconds the other → indeterminate.
        let p1m = parse_duration(XsdDatatype::Duration, "P1M").unwrap();
        let p30d = parse_duration(XsdDatatype::Duration, "P30D").unwrap();
        assert_eq!(cmp_duration(&p1m, &p30d), None);
        // dayTimeDuration is totally ordered.
        let h1 = parse_duration(XsdDatatype::DayTimeDuration, "PT1H").unwrap();
        let h2 = parse_duration(XsdDatatype::DayTimeDuration, "PT2H").unwrap();
        assert_eq!(cmp_duration(&h1, &h2), Some(Ordering::Less));
    }

    #[test]
    fn duration_canonical() {
        assert_eq!(
            parse_duration(XsdDatatype::Duration, "P1Y2M3DT4H5M6S")
                .unwrap()
                .canonical_lexical(),
            "P1Y2M3DT4H5M6S"
        );
        assert_eq!(
            parse_duration(XsdDatatype::Duration, "PT0S")
                .unwrap()
                .canonical_lexical(),
            "PT0S"
        );
        assert_eq!(
            parse_duration(XsdDatatype::DayTimeDuration, "PT1.5S")
                .unwrap()
                .canonical_lexical(),
            "PT1.5S"
        );
    }

    /// `"P9223372036854775807Y"` (`i64::MAX` years) must overflow `checked_mul(12)`
    /// on the way in, and negating `i64::MAX` months (via a leading `-`) must
    /// overflow `checked_neg` — both are typed `OutOfRange`, never a silently
    /// wrapped value.
    #[test]
    fn duration_month_overflow_is_out_of_range() {
        assert!(matches!(
            parse_duration(XsdDatatype::Duration, "P9223372036854775807Y"),
            Err(XsdError::OutOfRange { .. })
        ));
        assert!(matches!(
            parse_duration(XsdDatatype::Duration, "-P9223372036854775807Y"),
            Err(XsdError::OutOfRange { .. })
        ));
    }

    /// F3 regression: the lexical year domain is symmetric — `parse_ymd`/
    /// `parse_year_str` parse a sign-free magnitude into `i64` and negate it, so a
    /// lexical year ranges over `-i64::MAX..=i64::MAX`. `i64::MIN` (whose magnitude
    /// has no positive `i64` counterpart) is therefore NOT a representable year.
    /// Before this fix, `shift_year_month`, `add_seconds_decimal`, and the gYear
    /// arm's `checked_add` all narrowed into a bare `i64` (or let `checked_add`
    /// through) without excluding `i64::MIN`, so
    /// `"-9223372036854775807"^^xsd:gYear + "-P1Y"` constructed year `i64::MIN`:
    /// `fmt_year`'s unchecked `-year` then emitted the malformed lexical
    /// `--9223372036854775808` in release (round-trip broken — this crate's own
    /// parser rejects it) and panicked ("attempt to negate with overflow") in
    /// debug. Every one of the six reachable operator families — gYear ± ym,
    /// gYearMonth ± ym, date ± ym, dateTime ± ym, date − dt, dateTime − dt — must
    /// instead answer a typed `OutOfRange`, never a value and never a panic.
    #[test]
    fn year_arithmetic_rejects_i64_min_construction() {
        const MIN_YEAR: &str = "-9223372036854775807"; // -i64::MAX, the most negative representable year
        let minus_one_year = ymd(XsdDatatype::YearMonthDuration, "-P1Y");
        let one_day = ymd(XsdDatatype::DayTimeDuration, "P1D");

        // 1. gYear ± ym
        let gy = parse_gregorian(XsdDatatype::GYear, MIN_YEAR).unwrap();
        assert!(matches!(
            add_duration_to_gregorian(&gy, &minus_one_year),
            Err(XsdError::OutOfRange { .. })
        ));

        // 2. gYearMonth ± ym
        let gym = parse_gregorian(XsdDatatype::GYearMonth, &format!("{MIN_YEAR}-01")).unwrap();
        assert!(matches!(
            add_duration_to_gregorian(&gym, &minus_one_year),
            Err(XsdError::OutOfRange { .. })
        ));

        // 3. date ± ym
        let d = parse_date(&format!("{MIN_YEAR}-01-01")).unwrap();
        assert!(matches!(
            add_year_month_duration_to_date(&d, &minus_one_year),
            Err(XsdError::OutOfRange { .. })
        ));

        // 4. dateTime ± ym
        let dt = parse_datetime(&format!("{MIN_YEAR}-01-01T00:00:00")).unwrap();
        assert!(matches!(
            add_year_month_duration_to_datetime(&dt, &minus_one_year),
            Err(XsdError::OutOfRange { .. })
        ));

        // 5. date − dt: one day before Jan 1 of MIN_YEAR is Dec 31 of the year
        // below it, i.e. `i64::MIN`.
        assert!(matches!(
            subtract_day_time_duration_from_date(&d, &one_day),
            Err(XsdError::OutOfRange { .. })
        ));

        // 6. dateTime − dt: same one-day-earlier crossing.
        assert!(matches!(
            subtract_day_time_duration_from_datetime(&dt, &one_day),
            Err(XsdError::OutOfRange { .. })
        ));

        // The boundary year itself, `-i64::MAX`, is a genuinely representable
        // year and a zero-shift (or any shift that stays inside `i64`) must
        // still answer, not be swept up by an overly broad guard.
        assert_eq!(
            add_duration_to_gregorian(&gy, &ymd(XsdDatatype::YearMonthDuration, "P0M"))
                .unwrap()
                .canonical_lexical(),
            MIN_YEAR
        );
    }

    /// Defense-in-depth companion to the arithmetic-side guard above: `fmt_year`
    /// itself must be total over every `i64`, including `i64::MIN`, and the
    /// boundary year that IS representable (`-i64::MAX`) must format and
    /// round-trip through `parse_gregorian`/`canonical_lexical` unchanged.
    #[test]
    fn fmt_year_is_total_and_boundary_year_round_trips() {
        // `fmt_year` is private; exercise it through `canonical_lexical`, which is
        // the only way any caller ever observes its output. `i64::MIN` cannot be
        // constructed as a `year` field by any public arithmetic entry point
        // (pinned above), but `fmt_year` must not panic even if it somehow were —
        // reach it directly via a `Gregorian` built from `parse_gregorian` at the
        // one year that IS representable, `-i64::MAX`, plus a direct unit check
        // that `unsigned_abs` (not unary negation) is what backs the negative
        // branch.
        assert_eq!(i64::MIN.unsigned_abs(), 9_223_372_036_854_775_808u64);
        assert_eq!(fmt_year(i64::MIN), "-9223372036854775808"); // total: no panic, no wrap

        let g = parse_gregorian(XsdDatatype::GYear, "-9223372036854775807").unwrap();
        let lex = g.canonical_lexical();
        assert_eq!(lex, "-9223372036854775807");
        assert_eq!(
            parse_gregorian(XsdDatatype::GYear, &lex)
                .unwrap()
                .canonical_lexical(),
            lex
        );
    }

    /// XSD 1.1 Part 2's pattern facets on the two named duration subtypes:
    /// `yearMonthDuration` is `[^DT]*` (§3.4.27, no day component, no time part at
    /// all) and `dayTimeDuration` is `[^YM]*(T.*)?` (§3.4.26, no year/month
    /// component in the date part — an `M` inside the time part is minutes and is
    /// unrestricted). `xsd:duration` itself carries no pattern facet.
    #[test]
    fn duration_subtype_pattern_facets_are_enforced() {
        assert!(matches!(
            parse_duration(XsdDatatype::YearMonthDuration, "P1D"),
            Err(XsdError::InvalidLexical { .. })
        ));
        assert!(matches!(
            parse_duration(XsdDatatype::DayTimeDuration, "P1Y"),
            Err(XsdError::InvalidLexical { .. })
        ));
        // 'M' inside the TIME part is minutes, not months — unrestricted for
        // dayTimeDuration. Pin the parsed components, not just success.
        let minutes = parse_duration(XsdDatatype::DayTimeDuration, "PT1M").unwrap();
        assert_eq!(minutes.months(), 0);
        assert_eq!(minutes.seconds().canonical_lexical(), "60");
        // xsd:duration carries no pattern facet and accepts every component.
        let general = parse_duration(XsdDatatype::Duration, "P1Y1D").unwrap();
        assert_eq!(general.months(), 12);
        assert_eq!(general.seconds().canonical_lexical(), "86400");
    }

    /// A zero `yearMonthDuration` must canonicalize to `"P0M"` (the only lexical
    /// form its `[^DT]*` pattern facet permits), while a zero `dayTimeDuration`
    /// keeps `"PT0S"`; both must round-trip through `parse_duration`.
    #[test]
    fn duration_zero_lexical_is_subtype_correct() {
        let zero_ym = subtract_durations(
            &ymd(XsdDatatype::YearMonthDuration, "P1Y"),
            &ymd(XsdDatatype::YearMonthDuration, "P1Y"),
        )
        .unwrap();
        assert_eq!(zero_ym.canonical_lexical(), "P0M");
        assert_eq!(
            parse_duration(XsdDatatype::YearMonthDuration, &zero_ym.canonical_lexical())
                .unwrap()
                .canonical_lexical(),
            "P0M"
        );

        let zero_dt = subtract_durations(
            &ymd(XsdDatatype::DayTimeDuration, "PT1H"),
            &ymd(XsdDatatype::DayTimeDuration, "PT1H"),
        )
        .unwrap();
        assert_eq!(zero_dt.canonical_lexical(), "PT0S");
        assert_eq!(
            parse_duration(XsdDatatype::DayTimeDuration, &zero_dt.canonical_lexical())
                .unwrap()
                .canonical_lexical(),
            "PT0S"
        );
    }

    /// A `Duration` with strictly opposite-signed `(months, seconds)` components is
    /// outside the range of the lexical mapping (XSD 1.1 Part 2 §3.3.6) and must be
    /// unconstructible regardless of which arithmetic entry point would compute it.
    /// `Duration::new` is the single point every entry point funnels through, so it
    /// is exercised directly with both sign shapes; a companion assertion pins that
    /// `add_durations`/`subtract_durations` — now that the general `xsd:duration`
    /// tag is accepted and the old subtype gate is gone — reach that same
    /// `Duration::new` refusal, as `OutOfRange`, through BOTH public doors, rather
    /// than silently constructing a mixed-sign value.
    #[test]
    fn mixed_sign_duration_is_unconstructible() {
        // The guard this test protects is `Duration::new`'s sign coherence check —
        // the single point of construction every arithmetic entry point (addition
        // AND subtraction) funnels through. Exercise both sign directions
        // directly: (months: 12, seconds: -86400) is the shape `P1Y - P1D` would
        // reach; (months: -12, seconds: 86400) is the shape `-P1Y + P1D` would
        // reach. A guard placed in only one call site would leave one of these
        // constructible — pinning both proves it is not.
        assert!(matches!(
            Duration::new(12, Decimal::from_parts(-86_400, 0), XsdDatatype::Duration),
            Err(XsdError::OutOfRange { .. })
        ));
        assert!(matches!(
            Duration::new(-12, Decimal::from_parts(86_400, 0), XsdDatatype::Duration),
            Err(XsdError::OutOfRange { .. })
        ));

        // Both-public-doors form: the yearMonthDuration/dayTimeDuration subtype
        // gate that used to intercept a cross-subtype pair earlier, as a
        // TypeMismatch, is gone — the general `xsd:duration` tag is accepted, and
        // `Duration::new`'s sign guard is the one and only place left that can
        // still refuse the resulting mixed-sign pair.
        //
        // `add_durations`: a positive-months operand plus a negative-seconds
        // operand reaches (months: 12, seconds: -86400) directly.
        let ym = ymd(XsdDatatype::YearMonthDuration, "P1Y");
        let neg_day = ymd(XsdDatatype::DayTimeDuration, "-P1D");
        assert!(matches!(
            add_durations(&ym, &neg_day),
            Err(XsdError::OutOfRange { .. })
        ));
        // `subtract_durations`: two positive general-`xsd:duration` operands whose
        // difference is mixed-sign reaches the same guard via negate-then-add.
        let pos_year = ymd(XsdDatatype::Duration, "P1Y");
        let pos_day = ymd(XsdDatatype::Duration, "P1D");
        assert!(matches!(
            subtract_durations(&pos_year, &pos_day),
            Err(XsdError::OutOfRange { .. })
        ));
    }

    #[test]
    fn rejects_garbage() {
        assert!(parse_datetime("2024-01-01").is_err()); // no time
        assert!(parse_date("2024-13-01").is_err()); // month 13
        assert!(parse_time("12:00").is_err()); // no seconds
        assert!(parse_duration(XsdDatatype::Duration, "1Y").is_err()); // no P
        assert!(parse_datetime("2024-01-01T12:00:00+15:00").is_err()); // tz > 14h
    }

    #[test]
    fn gregorian_parse_roundtrip() {
        let g = parse_gregorian(XsdDatatype::GYear, "2024").unwrap();
        assert_eq!(g.canonical_lexical(), "2024");
        let g = parse_gregorian(XsdDatatype::GYear, "2024Z").unwrap();
        assert_eq!(g.canonical_lexical(), "2024Z");
        let g = parse_gregorian(XsdDatatype::GMonth, "--05").unwrap();
        assert_eq!(g.canonical_lexical(), "--05");
        let g = parse_gregorian(XsdDatatype::GDay, "---15").unwrap();
        assert_eq!(g.canonical_lexical(), "---15");
        let g = parse_gregorian(XsdDatatype::GYearMonth, "2024-05").unwrap();
        assert_eq!(g.canonical_lexical(), "2024-05");
        let g = parse_gregorian(XsdDatatype::GMonthDay, "--02-29").unwrap();
        assert_eq!(g.canonical_lexical(), "--02-29");
    }

    #[test]
    fn gregorian_cmp_same_type() {
        let a = parse_gregorian(XsdDatatype::GYear, "2023").unwrap();
        let b = parse_gregorian(XsdDatatype::GYear, "2024").unwrap();
        assert_eq!(cmp_gregorian(&a, &b), Some(Ordering::Less));
        let c = parse_gregorian(XsdDatatype::GMonth, "--03").unwrap();
        let d = parse_gregorian(XsdDatatype::GMonth, "--11").unwrap();
        assert_eq!(cmp_gregorian(&c, &d), Some(Ordering::Less));
    }

    #[test]
    fn gregorian_cross_type_incomparable() {
        let a = parse_gregorian(XsdDatatype::GYear, "2024").unwrap();
        let b = parse_gregorian(XsdDatatype::GMonth, "--05").unwrap();
        assert_eq!(cmp_gregorian(&a, &b), None);
    }
    #[test]
    fn datetime_from_unix_seconds_epoch() {
        let dt = datetime_from_unix_seconds(0);
        assert_eq!(dt.canonical_lexical(), "1970-01-01T00:00:00Z");
    }

    #[test]
    fn datetime_from_unix_seconds_known_timestamp() {
        // 2024-03-15T10:30:00Z = 2024-03-15 is day 19796 since epoch.
        // 10*3600 + 30*60 = 37800 seconds into the day.
        // 19796 * 86400 + 37800 = 1710495000
        let dt = datetime_from_unix_seconds(1_710_498_600);
        assert_eq!(dt.canonical_lexical(), "2024-03-15T10:30:00Z");
    }

    #[test]
    fn datetime_accessors_work() {
        let dt = parse_datetime("2024-03-15T10:30:45.5Z").unwrap();
        assert_eq!(dt.year(), 2024);
        assert_eq!(dt.month(), 3);
        assert_eq!(dt.day(), 15);
        assert_eq!(dt.hour(), 10);
        assert_eq!(dt.minute(), 30);
        assert_eq!(dt.timezone_minutes(), Some(0));
    }

    // ── fn:adjust-*-to-timezone (XPath F&O §9.6) ──────────────────────────────────

    #[test]
    fn adjust_datetime_shifts_same_instant() {
        // F&O worked example: 2002-03-07T10:00:00-07:00 adjusted to +10:00 becomes
        // 2002-03-08T03:00:00+10:00 — the same instant, re-expressed.
        let dt = parse_datetime("2002-03-07T10:00:00-07:00").unwrap();
        let adjusted = adjust_datetime_to_timezone(&dt, Some(10 * 3600)).unwrap();
        assert_eq!(adjusted.canonical_lexical(), "2002-03-08T03:00:00+10:00");
        // Same instant: comparing original and adjusted must be exactly Equal.
        assert_eq!(cmp_datetime(&dt, &adjusted), Some(Ordering::Equal));

        let a = parse_datetime("2024-01-01T00:00:00Z").unwrap();
        let b = adjust_datetime_to_timezone(&a, Some(3600)).unwrap();
        assert_eq!(b.canonical_lexical(), "2024-01-01T01:00:00+01:00");
        assert_eq!(cmp_datetime(&a, &b), Some(Ordering::Equal));
    }

    #[test]
    fn adjust_datetime_without_timezone_attaches_no_shift() {
        let dt = parse_datetime("2024-01-01T12:00:00").unwrap();
        let adjusted = adjust_datetime_to_timezone(&dt, Some(3600)).unwrap();
        // Local fields unchanged; only the timezone is attached.
        assert_eq!(adjusted.canonical_lexical(), "2024-01-01T12:00:00+01:00");
    }

    #[test]
    fn adjust_datetime_removes_timezone() {
        let dt = parse_datetime("2024-01-01T12:00:00Z").unwrap();
        let adjusted = adjust_datetime_to_timezone(&dt, None).unwrap();
        assert_eq!(adjusted.canonical_lexical(), "2024-01-01T12:00:00");
        assert_eq!(adjusted.timezone_minutes(), None);
    }

    #[test]
    fn adjust_datetime_timezone_boundary() {
        let dt = parse_datetime("2024-01-01T12:00:00Z").unwrap();
        // ±14:00 is accepted.
        assert!(adjust_datetime_to_timezone(&dt, Some(14 * 3600)).is_ok());
        assert!(adjust_datetime_to_timezone(&dt, Some(-14 * 3600)).is_ok());
        // Beyond ±14:00 is rejected.
        assert!(adjust_datetime_to_timezone(&dt, Some(14 * 3600 + 60)).is_err());
        assert!(adjust_datetime_to_timezone(&dt, Some(-14 * 3600 - 60)).is_err());
        // Non-whole-minute offsets are rejected.
        assert!(adjust_datetime_to_timezone(&dt, Some(90)).is_err());
        assert!(adjust_datetime_to_timezone(&dt, Some(3661)).is_err());
    }

    #[test]
    fn adjust_date_rolls_over_and_removes() {
        // Midnight in +10:00 shifted to -07:00: local = 00:00 - 17h, which rolls
        // back to the previous day (2002-03-06T07:00, date truncated to the date).
        let d = parse_date("2002-03-07+10:00").unwrap();
        let adjusted = adjust_date_to_timezone(&d, Some(-7 * 3600)).unwrap();
        assert_eq!(adjusted.canonical_lexical(), "2002-03-06-07:00");

        let no_tz = parse_date("2024-06-15").unwrap();
        let attached = adjust_date_to_timezone(&no_tz, Some(0)).unwrap();
        assert_eq!(attached.canonical_lexical(), "2024-06-15Z");

        let removed = adjust_date_to_timezone(&d, None).unwrap();
        assert_eq!(removed.canonical_lexical(), "2002-03-07");
    }

    #[test]
    fn adjust_time_wraps_and_removes() {
        let t = parse_time("10:00:00-07:00").unwrap();
        let adjusted = adjust_time_to_timezone(&t, Some(10 * 3600)).unwrap();
        assert_eq!(adjusted.canonical_lexical(), "03:00:00+10:00");

        let removed = adjust_time_to_timezone(&t, None).unwrap();
        assert_eq!(removed.canonical_lexical(), "10:00:00");

        let no_tz = parse_time("08:30:00").unwrap();
        let attached = adjust_time_to_timezone(&no_tz, Some(-5 * 3600)).unwrap();
        assert_eq!(attached.canonical_lexical(), "08:30:00-05:00");
    }

    // ── Duration ↔ calendar arithmetic: Appendix E month-end clamping ────────────

    // Brace kept on its own line (via `rustfmt::skip`) purely so this signature's
    // return type doesn't textually collide with `Duration::new`'s struct-literal
    // audit pattern (`rg 'Duration \{'`, used elsewhere to confirm every
    // construction site routes through the smart constructor) — this helper
    // already routes through `parse_duration`, not a struct literal.
    #[rustfmt::skip]
    fn ymd(dt: XsdDatatype, s: &str) -> Duration
    {
        parse_duration(dt, s).unwrap()
    }

    #[test]
    fn add_year_month_duration_clamps_to_month_end() {
        // Jan 31 + P1M: Feb 29 in a leap year, Feb 28 otherwise.
        let leap = parse_date("2024-01-31").unwrap();
        let p1m = ymd(XsdDatatype::YearMonthDuration, "P1M");
        assert_eq!(
            add_year_month_duration_to_date(&leap, &p1m)
                .unwrap()
                .canonical_lexical(),
            "2024-02-29"
        );
        let non_leap = parse_date("2023-01-31").unwrap();
        assert_eq!(
            add_year_month_duration_to_date(&non_leap, &p1m)
                .unwrap()
                .canonical_lexical(),
            "2023-02-28"
        );
        // Aug 31 + P1M = Sep 30 (Sep has 30 days).
        let aug31 = parse_date("2024-08-31").unwrap();
        assert_eq!(
            add_year_month_duration_to_date(&aug31, &p1m)
                .unwrap()
                .canonical_lexical(),
            "2024-09-30"
        );
        // Same clamping rule applies to dateTime.
        let leap_dt = parse_datetime("2024-01-31T10:15:00").unwrap();
        assert_eq!(
            add_year_month_duration_to_datetime(&leap_dt, &p1m)
                .unwrap()
                .canonical_lexical(),
            "2024-02-29T10:15:00"
        );
    }

    #[test]
    fn subtract_year_month_duration_clamps_to_month_end() {
        // Mar 31 - P1M = Feb 29 (2024 is a leap year).
        let d = parse_date("2024-03-31").unwrap();
        let p1m = ymd(XsdDatatype::YearMonthDuration, "P1M");
        assert_eq!(
            subtract_year_month_duration_from_date(&d, &p1m)
                .unwrap()
                .canonical_lexical(),
            "2024-02-29"
        );
    }

    #[test]
    fn day_time_duration_add_subtract_datetime() {
        let dt = parse_datetime("2024-01-01T23:00:00Z").unwrap();
        let p2h = ymd(XsdDatatype::DayTimeDuration, "PT2H");
        // Crosses midnight into the next day.
        assert_eq!(
            add_day_time_duration_to_datetime(&dt, &p2h)
                .unwrap()
                .canonical_lexical(),
            "2024-01-02T01:00:00Z"
        );
        assert_eq!(
            subtract_day_time_duration_from_datetime(&dt, &p2h)
                .unwrap()
                .canonical_lexical(),
            "2024-01-01T21:00:00Z"
        );
    }

    #[test]
    fn day_time_duration_add_to_date_rolls_over() {
        let d = parse_date("2024-01-31").unwrap();
        let p2d = ymd(XsdDatatype::DayTimeDuration, "P2D");
        assert_eq!(
            add_day_time_duration_to_date(&d, &p2d)
                .unwrap()
                .canonical_lexical(),
            "2024-02-02"
        );
        assert_eq!(
            subtract_day_time_duration_from_date(&d, &p2d)
                .unwrap()
                .canonical_lexical(),
            "2024-01-29"
        );
    }

    #[test]
    fn day_time_duration_add_to_time_wraps() {
        let t = parse_time("23:30:00").unwrap();
        let p1h = ymd(XsdDatatype::DayTimeDuration, "PT1H");
        // Wraps past midnight; only the time-of-day survives.
        assert_eq!(
            add_day_time_duration_to_time(&t, &p1h)
                .unwrap()
                .canonical_lexical(),
            "00:30:00"
        );
        assert_eq!(
            subtract_day_time_duration_from_time(&t, &p1h)
                .unwrap()
                .canonical_lexical(),
            "22:30:00"
        );
    }

    #[test]
    fn day_time_duration_add_with_fractional_seconds() {
        // `dt`'s seconds field and the duration's seconds component start at
        // DIFFERENT scales (2 fractional digits vs. 3) — `add_seconds_decimal`
        // must align them to the higher scale before adding rather than silently
        // truncating either side, which would be a silent precision loss.
        let dt = parse_datetime("2024-01-01T00:00:00.25Z").unwrap();
        let delta = ymd(XsdDatatype::DayTimeDuration, "PT0.125S");
        assert_eq!(
            add_day_time_duration_to_datetime(&dt, &delta)
                .unwrap()
                .canonical_lexical(),
            "2024-01-01T00:00:00.375Z"
        );
        assert_eq!(
            subtract_day_time_duration_from_datetime(&dt, &delta)
                .unwrap()
                .canonical_lexical(),
            "2024-01-01T00:00:00.125Z"
        );
    }

    #[test]
    fn day_time_duration_add_to_time_with_fractional_seconds() {
        // Same scale-alignment concern as
        // `day_time_duration_add_with_fractional_seconds`, exercised through the
        // time-only entry point (an independent call site of the same shared
        // `add_seconds_decimal` helper).
        let t = parse_time("00:00:00.5").unwrap();
        let delta = ymd(XsdDatatype::DayTimeDuration, "PT0.125S");
        assert_eq!(
            add_day_time_duration_to_time(&t, &delta)
                .unwrap()
                .canonical_lexical(),
            "00:00:00.625"
        );
    }

    #[test]
    fn duration_to_calendar_arithmetic_rejects_wrong_subtype() {
        let dt = parse_datetime("2024-01-01T00:00:00Z").unwrap();
        let general = ymd(XsdDatatype::Duration, "P1Y1D");
        assert!(add_year_month_duration_to_datetime(&dt, &general).is_err());
        assert!(add_day_time_duration_to_datetime(&dt, &general).is_err());
    }

    // ── Calendar-action classifier ─────────────────────────────────────────────────

    #[test]
    fn calendar_action_driver_matches_the_classifier_table_for_all_eight_sorts() {
        assert_eq!(
            actions(XsdDatatype::DateTime),
            (MonthAction::Clamped, SecondAction::Free)
        );
        assert_eq!(
            actions(XsdDatatype::Date),
            (MonthAction::Clamped, SecondAction::MidnightTruncating)
        );
        assert_eq!(
            actions(XsdDatatype::Time),
            (MonthAction::Absent, SecondAction::CyclicDay)
        );
        assert_eq!(
            actions(XsdDatatype::GYearMonth),
            (MonthAction::Free, SecondAction::Absent)
        );
        assert_eq!(
            actions(XsdDatatype::GYear),
            (MonthAction::Divisible12, SecondAction::Absent)
        );
        assert_eq!(
            actions(XsdDatatype::GMonth),
            (MonthAction::Cyclic12, SecondAction::Absent)
        );
        assert_eq!(
            actions(XsdDatatype::GMonthDay),
            (
                MonthAction::GMonthDayComposite,
                SecondAction::GMonthDayComposite
            )
        );
        assert_eq!(
            actions(XsdDatatype::GDay),
            (MonthAction::GDayComposite, SecondAction::GDayComposite)
        );
        // Every non-temporal datatype genuinely has no months field and no
        // seconds field, so it classifies the same way `time` does for months:
        // `Absent`/`Absent`.
        assert_eq!(
            actions(XsdDatatype::Integer),
            (MonthAction::Absent, SecondAction::Absent)
        );
        assert_eq!(
            actions(XsdDatatype::String),
            (MonthAction::Absent, SecondAction::Absent)
        );
        assert_eq!(
            actions(XsdDatatype::Duration),
            (MonthAction::Absent, SecondAction::Absent)
        );
    }

    /// THE load-bearing test for the two-component driver: XML Schema Appendix E
    /// requires months to be applied before seconds. Applying them in the other
    /// order produces a *different, wrong* result for this exact input, so this
    /// test pins both the correct answer and the incorrect alternative a
    /// days-first implementation would produce.
    #[test]
    fn component_order_is_months_before_seconds() {
        let dt = parse_datetime("2024-01-30T00:00:00").unwrap();
        let dur = ymd(XsdDatatype::Duration, "P1M1D");
        let result = add_duration_to_datetime(&dt, &dur).unwrap();
        // Months-first: Jan 30 clamps to Feb 29 (2024 is a leap year), then +1D
        // lands on Mar 1.
        assert_eq!(result.canonical_lexical(), "2024-03-01T00:00:00");
        // Days-first (wrong): Jan 30 + 1D = Jan 31, then +1M clamps to Feb 29.
        assert_ne!(result.canonical_lexical(), "2024-02-29T00:00:00");
    }

    /// A general `xsd:duration` with both components nonzero is accepted by the
    /// new primitive — impossible through either single-component function, both
    /// of which reject it (`duration_to_calendar_arithmetic_rejects_wrong_subtype`).
    #[test]
    fn general_duration_applies_to_instants() {
        let dt = parse_datetime("2024-01-01T00:00:00").unwrap();
        let dur = ymd(XsdDatatype::Duration, "P1Y1D");
        let result = add_duration_to_datetime(&dt, &dur).unwrap();
        assert_eq!(result.canonical_lexical(), "2025-01-02T00:00:00");
    }

    /// `date`'s `MidnightTruncating` second action: the duration is applied at
    /// midnight and only the resulting date is kept, so a sub-day remainder never
    /// errors — matching the shipped `add_day_time_duration_to_date`.
    #[test]
    fn date_plus_subday_duration_truncates_at_midnight() {
        let d = parse_date("2024-01-31").unwrap();
        let sub_day = ymd(XsdDatatype::Duration, "PT1H");
        let unchanged = add_duration_to_date(&d, &sub_day).unwrap();
        assert_eq!(unchanged.canonical_lexical(), "2024-01-31");

        let whole_day = ymd(XsdDatatype::Duration, "P1D");
        let rolled = add_duration_to_date(&d, &whole_day).unwrap();
        assert_eq!(rolled.canonical_lexical(), "2024-02-01");
    }

    /// `time` has no months field (`MonthAction::Absent`): a duration with a
    /// nonzero months component is a type error, while a pure-seconds duration
    /// still works.
    #[test]
    fn time_plus_months_is_a_type_error() {
        let t = parse_time("12:00:00").unwrap();
        let months = ymd(XsdDatatype::Duration, "P1M");
        assert!(add_duration_to_time(&t, &months).is_err());

        let hours = ymd(XsdDatatype::Duration, "PT2H");
        assert!(add_duration_to_time(&t, &hours).is_ok());
    }

    /// The relaxed guards on the ten F&O-named single-component functions: a
    /// general `xsd:duration` whose value happens to be pure-months or
    /// pure-seconds now passes, while a genuinely mixed general duration is still
    /// rejected by BOTH single-component forms (extending
    /// `duration_to_calendar_arithmetic_rejects_wrong_subtype`).
    #[test]
    fn relaxed_guards_accept_pure_component_general_durations() {
        let dt = parse_datetime("2024-01-01T00:00:00Z").unwrap();
        let pure_year = ymd(XsdDatatype::Duration, "P1Y");
        assert!(add_year_month_duration_to_datetime(&dt, &pure_year).is_ok());

        let pure_day = ymd(XsdDatatype::Duration, "P1D");
        assert!(add_day_time_duration_to_datetime(&dt, &pure_day).is_ok());
        let d = parse_date("2024-01-01").unwrap();
        assert!(add_day_time_duration_to_date(&d, &pure_day).is_ok());
        let t = parse_time("00:00:00").unwrap();
        assert!(add_day_time_duration_to_time(&t, &pure_day).is_ok());

        // A mixed general duration is still rejected by BOTH single-component
        // forms — the guard relaxation is strict, not a wholesale acceptance.
        let general = ymd(XsdDatatype::Duration, "P1Y1D");
        assert!(add_year_month_duration_to_datetime(&dt, &general).is_err());
        assert!(add_day_time_duration_to_datetime(&dt, &general).is_err());
    }

    // ── Gregorian ± duration through the classifier ────────────────────────────────

    /// The literal in-source table for `gregorian_duration_matrix`: one row per
    /// (Gregorian type × {months-accepted, months-rejected, days-accepted,
    /// days-rejected, sub-day, zero}) case that exists for that type — a cell
    /// whose action never accepts a component (e.g. `gYear`'s
    /// `SecondAction::Absent` never accepts a nonzero days shift, and `gMonth`'s
    /// `MonthAction::Cyclic12` never rejects a months shift) has no row, which is
    /// what "the 6-case grid per type collapses naturally" means.
    ///
    /// `(datatype, gregorian_lexical, duration_lexical,
    /// expected_canonical_lexical)` — `None` in the last slot means the row must
    /// be rejected as `XsdError::TypeMismatch`.
    #[test]
    fn gregorian_duration_matrix() {
        let rows: [(XsdDatatype, &str, &str, Option<&str>); 43] = [
            // ── gYearMonth (Free, Absent): 4 rows — Free never rejects ────────
            (XsdDatatype::GYearMonth, "2012-10", "P1Y1M", Some("2013-11")), // RDF4J's own pinned case
            (XsdDatatype::GYearMonth, "2024-01", "P1D", None),              // days-rejected: Absent
            (XsdDatatype::GYearMonth, "2024-01", "PT1H", None),             // sub-day
            (XsdDatatype::GYearMonth, "2024-01", "PT0S", Some("2024-01")),  // zero
            // ── gYear (`Divisible12`, Absent): 5 rows — no days-accepted ────────
            (XsdDatatype::GYear, "2024", "P1Y", Some("2025")), // months-accepted
            (XsdDatatype::GYear, "2024", "P1M", None),         // months-rejected: not a whole year
            (XsdDatatype::GYear, "2024", "P1D", None),         // days-rejected: Absent
            (XsdDatatype::GYear, "2024", "PT1H", None),        // sub-day
            (XsdDatatype::GYear, "2024", "PT0S", Some("2024")), // zero
            // ── gMonth (`Cyclic12`, Absent): 4 rows — `Cyclic12` never rejects ────
            (XsdDatatype::GMonth, "--12", "P1M", Some("--01")), // months-accepted, wraps
            (XsdDatatype::GMonth, "--05", "P1D", None),         // days-rejected: Absent
            (XsdDatatype::GMonth, "--05", "PT1H", None),        // sub-day
            (XsdDatatype::GMonth, "--05", "PT0S", Some("--05")), // zero
            // ── gMonthDay (GMonthDayComposite, decided by gmonthday_shift): 18 rows ──
            (XsdDatatype::GMonthDay, "--01-15", "P1M", Some("--02-15")), // months-accepted
            (XsdDatatype::GMonthDay, "--01-31", "P1M", None), // Feb 31 exists in no year — the clamped result varies by target-year leapness
            (XsdDatatype::GMonthDay, "--03-31", "P1M", Some("--04-30")), // April's length never depends on the anchor year, even though April 31 exists in no year
            (XsdDatatype::GMonthDay, "--08-31", "P2M", Some("--10-31")), // October always has 31 — the fix doesn't over-reject
            (XsdDatatype::GMonthDay, "--01-31", "P3M", Some("--04-30")), // April again, via a multi-month shift
            (XsdDatatype::GMonthDay, "--01-31", "P1D", Some("--02-01")), // January always has 31 days
            (XsdDatatype::GMonthDay, "--02-28", "P1D", None), // Feb 28 -> {Feb 29 | Mar 1}
            (XsdDatatype::GMonthDay, "--01-15", "PT1H", None), // sub-day
            (XsdDatatype::GMonthDay, "--01-15", "PT0S", Some("--01-15")), // zero
            // Every leap year's immediate next year is non-leap (leap years
            // are never consecutive), so a whole-year shift off Feb 29
            // always clamps to Feb 28 — the anchored oracle's own
            // adjudication of this case, which the previous day-existence
            // rule over-rejected.
            (XsdDatatype::GMonthDay, "--02-29", "P1Y", Some("--02-28")),
            // A 4-year carry is usually leap-to-leap, but not across a
            // century mark that is not itself divisible by 400 (2096 -> 2100
            // is the reachable example): both a leap and a non-leap target
            // year are real, so this is genuinely year-dependent.
            (XsdDatatype::GMonthDay, "--02-29", "P48M", None),
            // The unsound two-probe rule's counterexample: both 2000→2001 and
            // 2001→2002 see a non-leap February on the walk, so the old rule
            // accepted this and fabricated --03-01, but anchored at Dec 1,
            // 2003 the walk crosses leap February 2004 and lands on Feb 29 —
            // genuinely year-dependent.
            (XsdDatatype::GMonthDay, "--12-01", "P90D", None),
            // Another year-crossing walk that lands inside a February whose
            // leapness varies by anchor year.
            (XsdDatatype::GMonthDay, "--09-01", "P181D", None),
            // A year-dependent walk near a full year long. There is no
            // magnitude guard anymore — `gmonthday_shift` anchors a full
            // 400-year period regardless of |whole_days|, so this row is
            // just another genuinely ambiguous walk, not a boundary probe.
            (XsdDatatype::GMonthDay, "--12-01", "P364D", None),
            // A genuine year-crossing walk that IS year-independent: January
            // 1 follows December 31 in every year, leap or not.
            (XsdDatatype::GMonthDay, "--12-31", "P1D", Some("--01-01")),
            // The composite defect this fix closes: the OLD per-arm code
            // decided the months half (`--01-31 + P1M`, itself refused —
            // see the row above) before the day half ever ran, so it
            // wrongly refused this whole composite even though the FINISHED
            // answer is Mar 1 from every anchor (Feb 28+1d and Feb 29+1d
            // both land on Mar 1).
            (XsdDatatype::GMonthDay, "--01-31", "P1M1D", Some("--03-01")),
            // `--02-29 ± P365D` is invariant: a leap year's immediate
            // neighbors are never leap, so walking exactly 365 days from
            // Feb 29 always lands on the following Feb 28 — genuinely
            // year-independent even though the old ±364-day magnitude guard
            // refused it outright purely for being 365 or more.
            (XsdDatatype::GMonthDay, "--02-29", "P365D", Some("--02-28")),
            // A composite that carries a whole year plus a day: shift the
            // month/year first (Feb 29 -> Feb 28 next year, unaffected by
            // leapness since every leap year's next year is non-leap), then
            // the day (Feb 28 + 1d = Mar 1) — invariant from every anchor.
            (XsdDatatype::GMonthDay, "--02-29", "P1Y1D", Some("--03-01")),
            // ── F2 regression rows: huge-magnitude carries that used to wrap
            // (release) or panic (debug/overflow-checks) inside
            // `days_from_civil`'s unchecked `era * 146_097` before the
            // reduce-first fix in `gmonthday_shift` and the `i128`-internal
            // hardening of `days_from_civil`/`civil_from_days` — see both
            // functions' docs. Expected values computed independently in
            // Python from the same anchored-oracle definition the tests
            // above use (shift-then-clamp from every anchor in
            // `GMONTHDAY_ANCHOR_YEARS`), not from this crate's code.
            //
            // The pre-fix closed form answered this one correctly too
            // (`--01-15 + P4e17M -> --05-15`); the per-arm rewrite this
            // module replaced made it wrap to a false refusal or panic.
            (
                XsdDatatype::GMonthDay,
                "--01-15",
                "P400000000000000000M",
                Some("--05-15"),
            ),
            // The exact bisected wrap point of the F2 regression: one era
            // past this magnitude, `days_from_civil`'s `era * 146_097` term
            // first exceeds `i64::MAX`. Unambiguous from every anchor.
            (
                XsdDatatype::GMonthDay,
                "--01-15",
                "P303032819133169872M",
                Some("--01-15"),
            ),
            // A huge-magnitude day walk: `876_582_000_000 == 146_097 *
            // 6_000_000`, an exact multiple of the day-count period, so by
            // the periodicity argument `civil_from_days`'s own doc gives,
            // walking it from ANY anchor lands on the identical (month, day)
            // — provably identity, not merely "whatever the oracle happens
            // to say" — while still exercising the full `i128` civil-day
            // walk at a magnitude the old `i64` version could not have
            // survived (`~8.8e11` days is itself unremarkable, but every
            // anchor's `days_from_civil` result it is added to is not).
            (
                XsdDatatype::GMonthDay,
                "--01-15",
                "P876582000000D",
                Some("--01-15"),
            ),
            // ── gDay (GDayComposite, decided by gday_shift): 9 rows ───────────
            (XsdDatatype::GDay, "---15", "P1M", Some("---15")), // months-accepted: every month has a 15th
            (XsdDatatype::GDay, "---31", "P1M", None), // months-rejected: Jan 31 + 1M lands on Feb 28/29, anchor-dependent
            (XsdDatatype::GDay, "---15", "P1D", Some("---16")), // days-accepted
            (XsdDatatype::GDay, "---28", "P1D", None), // days-rejected: Feb 28 + 1d is Feb 29 or Mar 1, anchor-dependent
            (XsdDatatype::GDay, "---15", "PT1H", None), // sub-day
            (XsdDatatype::GDay, "---15", "PT0S", Some("---15")), // zero
            // F1 rows: cases the old `day <= 28`/`1..=28` sufficient
            // conditions wrongly refused despite a genuinely
            // month-independent answer from every anchor — see
            // `gday_shift`'s doc.
            (XsdDatatype::GDay, "---31", "P1D", Some("---01")), // day 31 exists only in 31-day months, every one followed by a 1st
            (XsdDatatype::GDay, "---29", "-P1D", Some("---28")), // every month with a 29th has a 28th before it
            (XsdDatatype::GDay, "---15", "P146097D", Some("---15")), // exactly one Gregorian period: identity from every anchor
        ];
        assert_eq!(rows.len(), 43);
        for (datatype, g_lex, dur_lex, expected) in rows {
            let g = parse_gregorian(datatype, g_lex).unwrap();
            let dur = ymd(XsdDatatype::Duration, dur_lex);
            let result = add_duration_to_gregorian(&g, &dur);
            match expected {
                Some(canon) => assert_eq!(
                    result.unwrap().canonical_lexical(),
                    canon,
                    "{datatype:?} {g_lex} + {dur_lex}"
                ),
                None => assert!(
                    matches!(result, Err(XsdError::TypeMismatch { .. })),
                    "{datatype:?} {g_lex} + {dur_lex} expected TypeMismatch, got {result:?}"
                ),
            }
        }
    }

    /// The `|whole_days| < 365` guard fires before probe unanimity is even
    /// checked: a 1461-day walk (four years plus a day, the classic "4-year
    /// cycle" magnitude) would agree across every probe year by 4-year-cycle
    /// coincidence yet is genuinely century-dependent (e.g. starting in 2100,
    /// a century non-leap year, it lands a day off) — exactly the unsound
    /// failure mode the magnitude guard exists to prevent without having to
    /// detect it directly.
    #[test]
    fn year_independence_rejects_the_century_leap_case() {
        let g = parse_gregorian(XsdDatatype::GMonthDay, "--01-15").unwrap();
        let dur = ymd(XsdDatatype::Duration, "P1461D");
        assert!(matches!(
            add_duration_to_gregorian(&g, &dur),
            Err(XsdError::TypeMismatch { .. })
        ));
    }

    /// `--02-29 + P1D` IS year-independent: the day after Feb 29 is always
    /// Mar 1, from every leap-year anchor there is. The probe-only-valid-years
    /// rule resolves this correctly without ever needing to clamp `--02-29`
    /// down to a non-leap probe's Feb 28 — see `gregorian_duration_matrix`'s
    /// `--02-28 + P1D` row for the genuinely ambiguous neighbor this is not.
    #[test]
    fn year_independence_accepts_the_day_after_leap_day() {
        let g = parse_gregorian(XsdDatatype::GMonthDay, "--02-29").unwrap();
        let dur = ymd(XsdDatatype::Duration, "P1D");
        let result = add_duration_to_gregorian(&g, &dur).unwrap();
        assert_eq!(result.canonical_lexical(), "--03-01");
    }

    /// The ground-truth oracle for `gMonthDay`'s PURE day-shift case (a
    /// composite through [`gmonthday_shift`] whose months component happens
    /// to be zero): anchor a `(month, day)` source at every year in
    /// `ANCHOR_YEARS` where that date is real, walk `whole_days` civil days
    /// from each anchor, and collect the resulting `(month, day)` pairs. A
    /// shift is genuinely year-independent iff every anchor lands on the
    /// same pair.
    ///
    /// For every `(month, day)` valid in some year and every magnitude this
    /// test sweeps (`|whole_days| <= 364`, both signs — well within
    /// [`gmonthday_shift`]'s unbounded range, since the magnitude guard the
    /// old per-arm rule needed no longer exists), this test asserts BOTH
    /// directions of agreement between the classifier and the oracle:
    ///
    /// - If the classifier **accepts**, the oracle set must be the singleton
    ///   `{result}` — soundness: the classifier never fabricates an answer
    ///   the true calendar disagrees with on some anchor. This is exactly
    ///   the property the reverted two-probe rule violated: it accepted
    ///   `--12-01 + P90D` and returned `--03-01`, while the oracle (anchored
    ///   at Dec 1, 2003) also contains `--02-29`.
    /// - If the classifier **rejects**, the oracle set must contain at least
    ///   two distinct pairs — completeness: the classifier never refuses a
    ///   shift that the calendar actually agrees on everywhere.
    ///
    /// `ANCHOR_YEARS` (1900..=2104) is a deliberately narrowed proleptic
    /// range, not the full `i64` year space: every disagreement this action
    /// can produce is a leap/non-leap difference between adjacent calendar
    /// years, and 1900..=2104 already contains that difference in its
    /// "ordinary" 4-year-cycle form many times over, plus the one kind of
    /// anchor year a wider range could add information about — a
    /// century year that is *not* divisible by 400 and so is non-leap
    /// despite being divisible by 4 (2100, included here).
    #[test]
    fn gmonthday_day_shift_agrees_with_the_anchored_oracle() {
        const ANCHOR_YEARS: std::ops::RangeInclusive<i64> = 1900..=2104;

        for month in 1u8..=12 {
            let max_day = days_in_month(A_LEAP_YEAR, month);
            for day in 1u8..=max_day {
                // Every anchor year in range for which (month, day) is a real
                // date, expressed as a civil day count — computed once per
                // (month, day), then reused (incrementally, not re-walked)
                // across all 729 shift magnitudes below.
                let bases: Vec<i128> = ANCHOR_YEARS
                    .clone()
                    .filter(|&y| day <= days_in_month(y, month))
                    .map(|y| days_from_civil(y, month, day))
                    .collect();
                assert!(
                    !bases.is_empty(),
                    "--{month:02}-{day:02} has no anchor year in {ANCHOR_YEARS:?}"
                );

                let g_lex = format!("--{month:02}-{day:02}");
                let g = parse_gregorian(XsdDatatype::GMonthDay, &g_lex).unwrap();

                for whole_days in -364i64..=364 {
                    let dur = Duration::new(
                        0,
                        Decimal::from_parts(i128::from(whole_days) * 86_400, 0),
                        XsdDatatype::DayTimeDuration,
                    )
                    .unwrap();

                    // Oracle: walk every valid anchor; stop scanning as soon
                    // as two distinct results are seen — a rejection only
                    // needs to be shown genuinely ambiguous, not fully
                    // enumerated, and every accept path below still scans
                    // every anchor because it must confirm there is no
                    // disagreement anywhere.
                    let mut oracle_first: Option<(u8, u8)> = None;
                    let mut oracle_ambiguous = false;
                    for &base in &bases {
                        let (_, nm, nd) = civil_from_days(base + i128::from(whole_days));
                        match oracle_first {
                            None => oracle_first = Some((nm, nd)),
                            Some(first) if first != (nm, nd) => {
                                oracle_ambiguous = true;
                                break;
                            }
                            Some(_) => {}
                        }
                    }

                    match add_duration_to_gregorian(&g, &dur) {
                        Ok(result) => {
                            assert!(
                                !oracle_ambiguous,
                                "{g_lex} + P{whole_days}D: classifier accepted but the oracle disagrees across anchors"
                            );
                            let (em, ed) = oracle_first.expect("bases is never empty");
                            assert_eq!(
                                result.canonical_lexical(),
                                format!("--{em:02}-{ed:02}"),
                                "{g_lex} + P{whole_days}D"
                            );
                        }
                        Err(XsdError::TypeMismatch { .. }) => {
                            assert!(
                                oracle_ambiguous,
                                "{g_lex} + P{whole_days}D: classifier rejected but every anchor agrees on {oracle_first:?}"
                            );
                        }
                        Err(other) => {
                            panic!("{g_lex} + P{whole_days}D: unexpected error {other:?}")
                        }
                    }
                }
            }
        }
    }

    /// The ground-truth oracle for `gMonthDay`'s PURE months-shift case (a
    /// composite through [`gmonthday_shift`] whose days component happens to
    /// be zero): anchor a `(month, day)` source at every year in
    /// `ANCHOR_YEARS` where that date is real, shift `months` (carrying years
    /// as needed), clamp the day down to the target month's actual length
    /// (XML Schema Appendix E), and collect the resulting `(month, day)`
    /// pairs. A shift is genuinely year-independent iff every anchor lands
    /// on the same clamped pair — exactly the same soundness/completeness
    /// contract as [`gmonthday_day_shift_agrees_with_the_anchored_oracle`],
    /// carried over to the month arm: an **accepted** shift's oracle set must
    /// be the singleton the classifier returned, and a **rejected** shift's
    /// oracle set must contain at least two distinct pairs.
    ///
    /// This is the property the previous day-existence rule violated in the
    /// opposite direction from the day arm's bug: instead of fabricating a
    /// wrong answer, it *over-rejected* `--03-31 + P1M`, refusing a shift
    /// whose clamped result (`--04-30`) is identical from every anchor
    /// because April's length never depends on the anchor year.
    ///
    /// `months` sweeps densely over `-48..=48` (covering every within-one-leap-cycle
    /// carry) plus a sparse set of larger magnitudes chosen to exercise
    /// deeper carries cheaply: an ordinary multi-decade carry (`1200` months
    /// = 100 years), a carry landing exactly on the century-mark alignment
    /// that makes a Feb-29 shift ambiguous (`2400` months = 200 years, a
    /// multiple of 4 but not of 400 years), and a carry landing exactly on
    /// one full 400-year Gregorian cycle (`4800` months), where the leap
    /// pattern repeats exactly and a Feb-29 shift is unambiguous again.
    #[test]
    fn gmonthday_month_shift_agrees_with_the_anchored_oracle() {
        const ANCHOR_YEARS: std::ops::RangeInclusive<i64> = 1900..=2104;
        let dense = (-48i64..=48).collect::<Vec<_>>();
        let sparse: Vec<i64> = vec![96, -96, 1200, -1200, 2400, -2400, 4800, -4800];

        for month in 1u8..=12 {
            let max_day = days_in_month(A_LEAP_YEAR, month);
            for day in 1u8..=max_day {
                let anchors: Vec<i64> = ANCHOR_YEARS
                    .clone()
                    .filter(|&y| day <= days_in_month(y, month))
                    .collect();
                assert!(
                    !anchors.is_empty(),
                    "--{month:02}-{day:02} has no anchor year in {ANCHOR_YEARS:?}"
                );

                let g_lex = format!("--{month:02}-{day:02}");
                let g = parse_gregorian(XsdDatatype::GMonthDay, &g_lex).unwrap();

                for &months in dense.iter().chain(sparse.iter()) {
                    if months == 0 {
                        continue; // identity — no months arm is exercised at all
                    }
                    let dur = Duration::new(
                        months,
                        Decimal::from_parts(0, 0),
                        XsdDatatype::YearMonthDuration,
                    )
                    .unwrap();

                    // Oracle: shift-then-clamp from every valid anchor; stop
                    // scanning as soon as two distinct results are seen.
                    let mut oracle_first: Option<(u8, u8)> = None;
                    let mut oracle_ambiguous = false;
                    for &anchor_year in &anchors {
                        let total = i64::from(month) - 1 + months;
                        let target_year = anchor_year + total.div_euclid(12);
                        let target_month = (total.rem_euclid(12) + 1) as u8;
                        let clamped_day = day.min(days_in_month(target_year, target_month));
                        let candidate = (target_month, clamped_day);
                        match oracle_first {
                            None => oracle_first = Some(candidate),
                            Some(first) if first != candidate => {
                                oracle_ambiguous = true;
                                break;
                            }
                            Some(_) => {}
                        }
                    }

                    match add_duration_to_gregorian(&g, &dur) {
                        Ok(result) => {
                            assert!(
                                !oracle_ambiguous,
                                "{g_lex} + P{months}M: classifier accepted but the oracle disagrees across anchors"
                            );
                            let (em, ed) = oracle_first.expect("anchors is never empty");
                            assert_eq!(
                                result.canonical_lexical(),
                                format!("--{em:02}-{ed:02}"),
                                "{g_lex} + P{months}M"
                            );
                        }
                        Err(XsdError::TypeMismatch { .. }) => {
                            assert!(
                                oracle_ambiguous,
                                "{g_lex} + P{months}M: classifier rejected but every anchor agrees on {oracle_first:?}"
                            );
                        }
                        Err(other) => {
                            panic!("{g_lex} + P{months}M: unexpected error {other:?}")
                        }
                    }
                }
            }
        }
    }

    /// A THIRD, independent ground-truth oracle — this time for the
    /// COMPOSITE case (`dur_months` and `whole_days` both nonzero) that
    /// neither oracle test above ever exercises. This is the exact defect
    /// this fix closes: the old per-arm code decided "is the months-only
    /// shift year-independent?" before the days half ever ran, so a
    /// composite whose intermediate (post-months) clamp is year-dependent
    /// but whose FINISHED answer is invariant was wrongly refused —
    /// `--01-31 + P1M1D` = `--03-01` from every anchor (Feb 28+1d and Feb
    /// 29+1d both land on Mar 1), yet the months half alone (`--01-31 +
    /// P1M`) is genuinely ambiguous and was refused outright.
    ///
    /// The oracle reimplements the anchored Appendix E walk straight-line —
    /// its own year-month shift arithmetic, matching
    /// `gmonthday_month_shift_agrees_with_the_anchored_oracle`'s oracle
    /// above, never [`shift_year_month`] or [`gmonthday_shift`] themselves,
    /// so a bug shared between a production helper and this test's oracle
    /// cannot hide a disagreement. It still calls
    /// [`days_in_month`]/[`days_from_civil`]/[`civil_from_days`] as
    /// ground-truth calendar primitives, exactly as both oracle tests above
    /// already do — those are tested independently elsewhere in this module
    /// and are not part of the year-independence LOGIC under test here.
    ///
    /// Same soundness/completeness contract as the two oracles above: an
    /// **accepted** shift's oracle set must be the singleton the classifier
    /// returned, and a **rejected** shift's oracle set must contain at least
    /// two distinct pairs.
    ///
    /// Grid, chosen to keep this test in the low single-digit seconds
    /// (`gmonthday_shift` walks up to 400 anchors per call, and this test's
    /// own oracle does too, so the combination count below times ~800
    /// anchor-steps is the real cost — a sparser grid is not less CORRECT,
    /// since `gmonthday_shift` has no bounded probe set for a sparse grid to
    /// accidentally miss, only less exhaustive):
    /// - every `(month, day)` valid in some year — 366 pairs, the same full
    ///   sweep both oracle tests above already do;
    /// - `months` densely over `-5..=5` plus sparse deep carries: `±100`
    ///   months (≈8 years), `±4800` months (exactly one full 400-year
    ///   Gregorian period, where a Feb-29 carry becomes unambiguous again),
    ///   and — the F2 regression grid extension — `±4×10¹⁷` and two
    ///   magnitudes beyond `3×10¹⁸`, all comfortably inside `i64`, but each
    ///   one FAR past the point where `days_from_civil`'s old unchecked
    ///   `era * 146_097` `i64` multiply would have wrapped (release) or
    ///   panicked (debug/overflow-checks) — see [`gmonthday_shift`]'s doc;
    /// - `whole_days` densely over `-10..=10` plus the eight magnitudes the
    ///   deleted `±364`-day guard used to treat specially (`±364`, `±365`,
    ///   `±366`, `±730`), plus — the same F2 extension — `±10⁸` and two
    ///   `±146_097·k` forms (exact multiples of the day-count period, so
    ///   they also cross-check the periodicity argument
    ///   [`gmonthday_shift`]'s doc makes for its own `whole_days` reduction).
    ///
    /// (The two oracle tests above sweep their single nonzero component far
    /// more densely — up to `±364` whole days, or `-48..=48` months — because
    /// each is a single loop; this test's grid is a full cross product of
    /// `(month, day) × months × whole_days`, so its density is deliberately
    /// narrower per dimension to land in the same total budget.)
    ///
    /// Mixed-sign `(months, whole_days)` pairs are skipped: `Duration::new`
    /// refuses a mixed-sign general duration outright (XSD 1.1 Part 2
    /// §3.3.6), so there is no value to construct or test for those
    /// combinations — they lie outside the value space, not outside this
    /// oracle's coverage.
    #[test]
    fn gmonthday_composite_shift_agrees_with_the_anchored_oracle() {
        let months_grid: Vec<i64> = (-5i64..=5)
            .chain([
                100,
                -100,
                4800,
                -4800,
                // F2 regression: magnitudes past the old bisected wrap point
                // (`era * 146_097` first exceeds `i64::MAX` around
                // `2.5e16` years, i.e. `~3.03e17` months).
                400_000_000_000_000_000,
                -400_000_000_000_000_000,
                3_500_000_000_000_000_000,
                -3_500_000_000_000_000_000,
                5_000_000_000_000_000_000,
                -5_000_000_000_000_000_000,
            ])
            .collect();
        let days_grid: Vec<i64> = (-10i64..=10)
            .chain([
                364,
                -364,
                365,
                -365,
                366,
                -366,
                730,
                -730,
                // F2 regression: a plain huge magnitude and two exact
                // multiples of the 146_097-day period.
                100_000_000,
                -100_000_000,
                146_097 * 2,
                -(146_097 * 2),
                146_097 * 1_000_000,
                -(146_097 * 1_000_000),
            ])
            .collect();

        for month in 1u8..=12 {
            let max_day = days_in_month(A_LEAP_YEAR, month);
            for day in 1u8..=max_day {
                let g_lex = format!("--{month:02}-{day:02}");
                let g = parse_gregorian(XsdDatatype::GMonthDay, &g_lex).unwrap();

                for &months in &months_grid {
                    for &whole_days in &days_grid {
                        if months == 0 && whole_days == 0 {
                            continue; // identity — no arm exercised at all
                        }
                        let m_sign = months.signum();
                        let d_sign = whole_days.signum();
                        if m_sign != 0 && d_sign != 0 && m_sign != d_sign {
                            continue; // mixed-sign: not a constructible Duration
                        }

                        // Independent oracle: anchor at every year in one
                        // full 400-year Gregorian period where (month, day)
                        // is real, shift `months` (straight-line year-month
                        // arithmetic, not `shift_year_month`), clamp against
                        // the target year's real month length, walk
                        // `whole_days` civil days, and collect the results.
                        let mut oracle_first: Option<(u8, u8)> = None;
                        let mut oracle_ambiguous = false;
                        for anchor_year in GMONTHDAY_ANCHOR_YEARS {
                            if day > days_in_month(anchor_year, month) {
                                continue; // not a real anchor for this source
                            }
                            let total = i64::from(month) - 1 + months;
                            let target_year = anchor_year + total.div_euclid(12);
                            let target_month = (total.rem_euclid(12) + 1) as u8;
                            let clamped_day = day.min(days_in_month(target_year, target_month));
                            let base = days_from_civil(target_year, target_month, clamped_day);
                            let shifted = base + i128::from(whole_days);
                            let (_, nm, nd) = civil_from_days(shifted);
                            match oracle_first {
                                None => oracle_first = Some((nm, nd)),
                                Some(first) if first != (nm, nd) => {
                                    oracle_ambiguous = true;
                                    break;
                                }
                                Some(_) => {}
                            }
                        }

                        let dur = Duration::new(
                            months,
                            Decimal::from_parts(i128::from(whole_days) * 86_400, 0),
                            XsdDatatype::Duration,
                        )
                        .unwrap();

                        match add_duration_to_gregorian(&g, &dur) {
                            Ok(result) => {
                                assert!(
                                    !oracle_ambiguous,
                                    "{g_lex} + P{months}M{whole_days}D: classifier accepted but the oracle disagrees across anchors"
                                );
                                let (em, ed) =
                                    oracle_first.expect("at least one anchor is always real");
                                assert_eq!(
                                    result.canonical_lexical(),
                                    format!("--{em:02}-{ed:02}"),
                                    "{g_lex} + P{months}M{whole_days}D"
                                );
                            }
                            Err(XsdError::TypeMismatch { .. }) => {
                                assert!(
                                    oracle_ambiguous,
                                    "{g_lex} + P{months}M{whole_days}D: classifier rejected but every anchor agrees on {oracle_first:?}"
                                );
                            }
                            Err(other) => {
                                panic!(
                                    "{g_lex} + P{months}M{whole_days}D: unexpected error {other:?}"
                                )
                            }
                        }
                    }
                }
            }
        }
    }

    /// A FOURTH, independent ground-truth oracle — this time for `gDay`
    /// ([`MonthAction::GDayComposite`]/[`SecondAction::GDayComposite`],
    /// decided by [`gday_shift`]), one field narrower than the three
    /// `gMonthDay` oracles above: `gDay` has no month field of its own, so
    /// its anchor set is every `(year, month)` PAIR in one full 400-year
    /// Gregorian period ([`GMONTHDAY_ANCHOR_YEARS`] × all twelve months) for
    /// which the source day is real — see [`gday_shift`]'s doc for why that
    /// is the correct construction, not `gmonthday_shift`'s own fixed-month,
    /// year-only anchor set.
    ///
    /// The oracle reimplements the anchored Appendix E walk straight-line —
    /// its own year-month shift and day-count arithmetic, never
    /// [`shift_year_month`] or [`gday_shift`] themselves, so a bug shared
    /// between a production helper and this test's oracle cannot hide a
    /// disagreement — the same independence
    /// [`gmonthday_composite_shift_agrees_with_the_anchored_oracle`]'s oracle
    /// keeps. It still calls
    /// [`days_in_month`]/[`days_from_civil`]/[`civil_from_days`] as
    /// ground-truth calendar primitives, exactly as every oracle test in this
    /// module already does.
    ///
    /// Same soundness/completeness contract as the three `gMonthDay` oracles:
    /// an **accepted** shift's oracle set must be the singleton day the
    /// classifier returned, and a **rejected** shift's oracle set must
    /// contain at least two distinct days.
    ///
    /// Grid, measured (not merely estimated) to land in a low-single-digit-
    /// seconds budget: this test's 4800-anchor set is twelve times
    /// [`gmonthday_composite_shift_agrees_with_the_anchored_oracle`]'s
    /// 400-anchor `gMonthDay` set — one `(year, month)` pair per anchor
    /// instead of one year — and early-exit on the first disagreement means
    /// an ACCEPTED combination (the common case for most of this sweep) pays
    /// for a full 4800-anchor scan on both the classifier side and this
    /// oracle's own side, twice over. A grid as dense per-dimension as that
    /// test's own (`-13..=13` months, `-60..=60` whole_days) measured at
    /// roughly 17s here — sound, but well past this test's own budget — so
    /// the dense ranges below are narrower (`-3..=3` months, `-4..=4`
    /// whole_days, ~2.9s measured), while every source day `1..=31` and every
    /// sparse magnitude stay in unchanged: `months`' sparse set is the same
    /// deep-carry set
    /// [`gmonthday_month_shift_agrees_with_the_anchored_oracle`] uses (an
    /// ordinary multi-decade carry, a century-alignment carry, and a carry
    /// landing exactly on one full 400-year period), and `whole_days`' sparse
    /// set keeps the eight magnitudes the deleted `±364`-day-class guard used
    /// to treat specially, plus two exact multiples of the 146,097-day period
    /// (one and three full periods) that cross-check [`gday_shift`]'s own
    /// reduce-first periodicity argument — the boundary-and-magnitude
    /// coverage a property test exists to buy, which a narrower *dense*
    /// sweep does not give up.
    ///
    /// Mixed-sign `(months, whole_days)` pairs are skipped for the same
    /// reason [`gmonthday_composite_shift_agrees_with_the_anchored_oracle`]
    /// skips them: `Duration::new` refuses a mixed-sign general duration
    /// outright (XSD 1.1 Part 2 §3.3.6), so there is no value to construct.
    #[test]
    fn gday_shift_agrees_with_the_anchored_oracle() {
        let months_grid: Vec<i64> = (-3i64..=3)
            .chain([96, -96, 1200, -1200, 2400, -2400, 4800, -4800])
            .collect();
        let days_grid: Vec<i64> = (-4i64..=4)
            .chain([
                364,
                -364,
                365,
                -365,
                366,
                -366,
                730,
                -730,
                146_097,
                -146_097,
                146_097 * 3,
                -(146_097 * 3),
            ])
            .collect();

        for day in 1u8..=31 {
            let g_lex = format!("---{day:02}");
            let g = parse_gregorian(XsdDatatype::GDay, &g_lex).unwrap();

            for &months in &months_grid {
                for &whole_days in &days_grid {
                    if months == 0 && whole_days == 0 {
                        continue; // identity — no arm exercised at all
                    }
                    let m_sign = months.signum();
                    let d_sign = whole_days.signum();
                    if m_sign != 0 && d_sign != 0 && m_sign != d_sign {
                        continue; // mixed-sign: not a constructible Duration
                    }

                    // Independent oracle: anchor at every (year, month) pair
                    // in one full 400-year Gregorian period where `day` is
                    // real, shift `months` (straight-line year-month
                    // arithmetic, not `shift_year_month`), clamp against the
                    // target month's real length, walk `whole_days` civil
                    // days, and collect the resulting days.
                    let mut oracle_first: Option<u8> = None;
                    let mut oracle_ambiguous = false;
                    'anchors: for anchor_year in GMONTHDAY_ANCHOR_YEARS {
                        for anchor_month in 1u8..=12 {
                            if day > days_in_month(anchor_year, anchor_month) {
                                continue; // not a real anchor for this source
                            }
                            let total = i64::from(anchor_month) - 1 + months;
                            let target_year = anchor_year + total.div_euclid(12);
                            let target_month = (total.rem_euclid(12) + 1) as u8;
                            let clamped_day = day.min(days_in_month(target_year, target_month));
                            let base = days_from_civil(target_year, target_month, clamped_day);
                            let shifted = base + i128::from(whole_days);
                            let (_, _nm, nd) = civil_from_days(shifted);
                            match oracle_first {
                                None => oracle_first = Some(nd),
                                Some(first) if first != nd => {
                                    oracle_ambiguous = true;
                                    break 'anchors;
                                }
                                Some(_) => {}
                            }
                        }
                    }

                    let dur = Duration::new(
                        months,
                        Decimal::from_parts(i128::from(whole_days) * 86_400, 0),
                        XsdDatatype::Duration,
                    )
                    .unwrap();

                    match add_duration_to_gregorian(&g, &dur) {
                        Ok(result) => {
                            assert!(
                                !oracle_ambiguous,
                                "{g_lex} + P{months}M{whole_days}D: classifier accepted but the oracle disagrees across anchors"
                            );
                            let ed = oracle_first.expect("at least one anchor is always real");
                            assert_eq!(
                                result.canonical_lexical(),
                                format!("---{ed:02}"),
                                "{g_lex} + P{months}M{whole_days}D"
                            );
                        }
                        Err(XsdError::TypeMismatch { .. }) => {
                            assert!(
                                oracle_ambiguous,
                                "{g_lex} + P{months}M{whole_days}D: classifier rejected but every anchor agrees on {oracle_first:?}"
                            );
                        }
                        Err(other) => {
                            panic!("{g_lex} + P{months}M{whole_days}D: unexpected error {other:?}")
                        }
                    }
                }
            }
        }
    }

    /// `gMonth`'s `Cyclic12` action is the quotient map `ℤ → ℤ/12`: it wraps
    /// correctly at the year boundary, and — because the reduce-first bound
    /// (`month - 1 + months.rem_euclid(12) <= 22`, proven in `drive_gregorian`'s
    /// doc) holds for every `i64`, not just small ones — a huge months value
    /// neither panics nor errors.
    #[test]
    fn gmonth_cycle_wraps_without_overflow() {
        let g = parse_gregorian(XsdDatatype::GMonth, "--12").unwrap();
        let dur = ymd(XsdDatatype::Duration, "P1M");
        let result = add_duration_to_gregorian(&g, &dur).unwrap();
        assert_eq!(result.canonical_lexical(), "--01");

        let huge = Duration::new(
            i64::MAX,
            Decimal::from_parts(0, 0),
            XsdDatatype::YearMonthDuration,
        )
        .unwrap();
        let g2 = parse_gregorian(XsdDatatype::GMonth, "--01").unwrap();
        assert!(add_duration_to_gregorian(&g2, &huge).is_ok());
    }

    /// `subtract_duration_from_gregorian` is negate-then-add, exercised
    /// independently of the addition matrix above.
    #[test]
    fn gregorian_subtraction_is_negate_then_add() {
        let g = parse_gregorian(XsdDatatype::GYear, "2025").unwrap();
        let dur = ymd(XsdDatatype::Duration, "P1Y");
        let result = subtract_duration_from_gregorian(&g, &dur).unwrap();
        assert_eq!(result.canonical_lexical(), "2024");
    }

    /// A zero duration is identity for every Gregorian type, including a
    /// timezone-carrying value — Appendix E step E[3] carries the timezone
    /// through unchanged.
    #[test]
    fn gregorian_zero_duration_preserves_timezone() {
        let g = parse_gregorian(XsdDatatype::GYear, "2024Z").unwrap();
        let dur = ymd(XsdDatatype::Duration, "PT0S");
        let result = add_duration_to_gregorian(&g, &dur).unwrap();
        assert_eq!(result.canonical_lexical(), "2024Z");
    }

    // ── subtract-{dateTimes,dates,times} → dayTimeDuration ────────────────────────

    #[test]
    fn subtract_datetimes_across_timezones() {
        let a = parse_datetime("2000-10-30T06:12:00-05:00").unwrap();
        let b = parse_datetime("1999-11-28T09:00:00-13:00").unwrap();
        let d = subtract_datetimes(&a, &b).unwrap();
        assert_eq!(d.datatype(), XsdDatatype::DayTimeDuration);
        // Sanity: the difference should be a large positive dayTimeDuration
        // (a is about a year after b).
        assert!(d.seconds().signum() > 0);

        // Same instant, expressed in different offsets → zero difference.
        let x = parse_datetime("2024-01-01T00:00:00Z").unwrap();
        let y = parse_datetime("2024-01-01T01:00:00+01:00").unwrap();
        let zero = subtract_datetimes(&x, &y).unwrap();
        assert!(zero.seconds().is_zero());
    }

    #[test]
    fn subtract_datetimes_indeterminate_mix_is_error() {
        let with_tz = parse_datetime("2024-01-01T00:00:00Z").unwrap();
        let without_tz = parse_datetime("2024-01-01T00:00:00").unwrap();
        assert!(subtract_datetimes(&with_tz, &without_tz).is_err());
        assert!(subtract_datetimes(&without_tz, &with_tz).is_err());
        // Both untimezoned is fine (naive difference).
        let a = parse_datetime("2024-01-02T00:00:00").unwrap();
        let b = parse_datetime("2024-01-01T00:00:00").unwrap();
        let d = subtract_datetimes(&a, &b).unwrap();
        assert_eq!(d.seconds().canonical_lexical(), "86400");
    }

    #[test]
    fn subtract_dates_and_times() {
        let a = parse_date("2024-01-03").unwrap();
        let b = parse_date("2024-01-01").unwrap();
        let d = subtract_dates(&a, &b).unwrap();
        assert_eq!(d.seconds().canonical_lexical(), "172800"); // 2 days

        let t1 = parse_time("10:00:00").unwrap();
        let t2 = parse_time("08:30:00").unwrap();
        let dt = subtract_times(&t1, &t2).unwrap();
        assert_eq!(dt.seconds().canonical_lexical(), "5400"); // 1.5 hours
    }

    /// `instant_diff` (shared by `subtract_datetimes`/`subtract_dates`/
    /// `subtract_times`) must align mismatched fractional-second scales before
    /// subtracting, exactly as `add_seconds_decimal` must — see
    /// `day_time_duration_add_with_fractional_seconds`'s identical concern on the
    /// addition side.
    #[test]
    fn subtract_datetimes_with_fractional_seconds() {
        let a = parse_datetime("2024-01-01T00:00:00.5Z").unwrap();
        let b = parse_datetime("2024-01-01T00:00:00.125Z").unwrap();
        let d = subtract_datetimes(&a, &b).unwrap();
        assert_eq!(d.seconds().canonical_lexical(), "0.375");

        // Reversed operands: the sign flips, magnitude unchanged.
        let d = subtract_datetimes(&b, &a).unwrap();
        assert_eq!(d.seconds().canonical_lexical(), "-0.375");
    }

    #[test]
    fn subtract_times_with_fractional_seconds() {
        let a = parse_time("00:00:01.75").unwrap();
        let b = parse_time("00:00:00.25").unwrap();
        let d = subtract_times(&a, &b).unwrap();
        assert_eq!(d.seconds().canonical_lexical(), "1.5");
    }

    #[test]
    fn temporal_seconds_remain_exact_past_bounded_decimal_scale() {
        let tick = "0.00000000000000000001";
        let before = parse_datetime("2024-01-01T00:00:00Z").unwrap();
        let after = parse_datetime("2024-01-01T00:00:00.00000000000000000001Z").unwrap();
        assert_eq!(
            subtract_datetimes(&after, &before)
                .unwrap()
                .seconds()
                .canonical_lexical(),
            tick
        );
        let duration = ymd(XsdDatatype::DayTimeDuration, "PT0.00000000000000000001S");
        assert_eq!(duration.seconds().canonical_lexical(), tick);
        assert_eq!(
            add_day_time_duration_to_datetime(&before, &duration)
                .unwrap()
                .canonical_lexical(),
            after.canonical_lexical()
        );
        let reverse = subtract_day_time_duration_from_datetime(&before, &duration).unwrap();
        assert_eq!(
            reverse.canonical_lexical(),
            "2023-12-31T23:59:59.99999999999999999999Z"
        );
    }

    #[test]
    fn duration_seconds_exceed_i128_without_narrowing() {
        let past_i128 = "170141183460469231731687303715884105728";
        let duration = ymd(
            XsdDatatype::DayTimeDuration,
            "PT170141183460469231731687303715884105728S",
        );
        assert_eq!(duration.seconds().canonical_lexical(), past_i128);
        let one = ymd(XsdDatatype::DayTimeDuration, "PT1S");
        let added = add_durations(&duration, &one).unwrap();
        assert_eq!(
            added.seconds().canonical_lexical(),
            "170141183460469231731687303715884105729"
        );
    }

    #[test]
    fn wide_day_hour_and_minute_fields_match_seconds() {
        let wide = "170141183460469231731687303715884105728";
        let count: Integer = wide.parse().unwrap();
        for (lexical, factor) in [
            (format!("P{wide}D"), 86_400),
            (format!("PT{wide}H"), 3_600),
            (format!("PT{wide}M"), 60),
        ] {
            let weighted = &count * &Integer::from_i128(factor);
            let seconds_form = format!("PT{weighted}S");
            let from_component = ymd(XsdDatatype::DayTimeDuration, &lexical);
            let from_seconds = ymd(XsdDatatype::DayTimeDuration, &seconds_form);
            assert_eq!(
                from_component.seconds(),
                from_seconds.seconds(),
                "{lexical}"
            );
            let invalid = format!("{lexical}Q");
            assert!(parse_duration(XsdDatatype::DayTimeDuration, &invalid).is_err());
        }
    }

    #[test]
    fn time_wraps_huge_positive_and_negative_durations() {
        let base = parse_time("12:34:56").unwrap();
        let whole_days = format!("86400{}", "0".repeat(40));
        let positive = ymd(
            XsdDatatype::DayTimeDuration,
            &format!("PT{whole_days}.00000000000000000001S"),
        );
        let negative = ymd(
            XsdDatatype::DayTimeDuration,
            &format!("-PT{whole_days}.00000000000000000001S"),
        );
        assert_eq!(
            add_day_time_duration_to_time(&base, &positive)
                .unwrap()
                .canonical_lexical(),
            "12:34:56.00000000000000000001"
        );
        assert_eq!(
            add_day_time_duration_to_time(&base, &negative)
                .unwrap()
                .canonical_lexical(),
            "12:34:55.99999999999999999999"
        );
    }

    /// `op:subtract-dates`'s timezone-indeterminacy rule (a hard `Indeterminate`
    /// when exactly one side carries a timezone — see `instant_diff`'s docs), pinned
    /// independently of `subtract_datetimes_indeterminate_mix_is_error`: the dateTime
    /// form is not the only caller of the shared `instant_diff` helper, and a defect
    /// specific to the date-only zeroed-time-of-day path would have no other test to
    /// catch it.
    #[test]
    fn subtract_dates_indeterminate_mix_is_error() {
        let with_tz = parse_date("2024-01-01Z").unwrap();
        let without_tz = parse_date("2024-01-01").unwrap();
        assert!(subtract_dates(&with_tz, &without_tz).is_err());
        assert!(subtract_dates(&without_tz, &with_tz).is_err());
        // Both timezoned, and both untimezoned, are fine.
        assert!(subtract_dates(&with_tz, &with_tz).is_ok());
        assert!(subtract_dates(&without_tz, &without_tz).is_ok());
    }

    /// `op:subtract-times`'s twin of `subtract_dates_indeterminate_mix_is_error` —
    /// see that test's doc comment for why the dateTime coverage alone does not
    /// pin this.
    #[test]
    fn subtract_times_indeterminate_mix_is_error() {
        let with_tz = parse_time("10:00:00Z").unwrap();
        let without_tz = parse_time("10:00:00").unwrap();
        assert!(subtract_times(&with_tz, &without_tz).is_err());
        assert!(subtract_times(&without_tz, &with_tz).is_err());
        assert!(subtract_times(&with_tz, &with_tz).is_ok());
        assert!(subtract_times(&without_tz, &without_tz).is_ok());
    }

    // ── Duration arithmetic (XPath F&O §8.4) ─────────────────────────────────────

    #[test]
    fn duration_add_subtract_same_subtype() {
        let a = ymd(XsdDatatype::YearMonthDuration, "P1Y");
        let b = ymd(XsdDatatype::YearMonthDuration, "P6M");
        assert_eq!(add_durations(&a, &b).unwrap().canonical_lexical(), "P1Y6M");
        assert_eq!(
            subtract_durations(&a, &b).unwrap().canonical_lexical(),
            "P6M"
        );

        let x = ymd(XsdDatatype::DayTimeDuration, "PT1H");
        let y = ymd(XsdDatatype::DayTimeDuration, "PT30M");
        assert_eq!(
            add_durations(&x, &y).unwrap().canonical_lexical(),
            "PT1H30M"
        );
        assert_eq!(
            subtract_durations(&x, &y).unwrap().canonical_lexical(),
            "PT30M"
        );
    }

    /// Inverted from (and renamed from) a test that once pinned the opposite
    /// behavior: F&O restricts `+`/`-`/`*`//` to the two named subtypes, but
    /// PurRDF's RDF4J-permissiveness ruling accepts the general `xsd:duration`
    /// too, in both the mixed-subtype and the general-plus-general case. Both
    /// assertions pin the exact result value AND its exact result datatype — a
    /// bare `is_ok()` would not show the tag-join rule landed correctly.
    #[test]
    fn duration_add_mixes_subtypes_into_general_duration() {
        // yearMonthDuration + dayTimeDuration: neither operand declares the same
        // tag as the other, so the result is the general `xsd:duration`.
        let ym = ymd(XsdDatatype::YearMonthDuration, "P1Y");
        let dt = ymd(XsdDatatype::DayTimeDuration, "PT1H");
        let sum = add_durations(&ym, &dt).unwrap();
        assert_eq!(sum.canonical_lexical(), "P1YT1H");
        assert_eq!(sum.datatype(), XsdDatatype::Duration);

        // general + general: both operands already declare the general tag, and
        // an already-general tag stays general.
        let general_a = ymd(XsdDatatype::Duration, "P1Y1D");
        let general_b = ymd(XsdDatatype::Duration, "P1D");
        let sum = add_durations(&general_a, &general_b).unwrap();
        assert_eq!(sum.canonical_lexical(), "P1Y2D");
        assert_eq!(sum.datatype(), XsdDatatype::Duration);
    }

    /// Dual discriminator A: `P1Y - P1Y` computes the pair `(0, 0)`, which is indistinguishable
    /// from a pure `dayTimeDuration` zero by VALUE alone — only the declared-tag
    /// join rule (never a components-based one) keeps the result tagged
    /// `yearMonthDuration`, which is why its canonical lexical is `"P0M"` and not
    /// `"PT0S"`.
    #[test]
    fn zero_result_keeps_the_operand_subtype() {
        let a = ymd(XsdDatatype::YearMonthDuration, "P1Y");
        let b = ymd(XsdDatatype::YearMonthDuration, "P1Y");
        let diff = subtract_durations(&a, &b).unwrap();
        assert_eq!(diff.canonical_lexical(), "P0M");
        assert_eq!(diff.datatype(), XsdDatatype::YearMonthDuration);
    }

    /// Dual discriminator B: `P1M + PT0S` computes the pair `(1, 0)`, which looks
    /// exactly like a pure `yearMonthDuration` value by VALUE alone — only the
    /// declared-tag join rule (the operands' tags differ: `yearMonthDuration` vs.
    /// `dayTimeDuration`) keeps the result tagged as the general `xsd:duration`
    /// rather than `yearMonthDuration`. A+B together force the tag-join rule to be
    /// syntactic on tags, never a function of the computed components.
    #[test]
    fn mixed_subtype_sum_is_the_general_duration() {
        let a = ymd(XsdDatatype::YearMonthDuration, "P1M");
        let b = ymd(XsdDatatype::DayTimeDuration, "PT0S");
        let sum = add_durations(&a, &b).unwrap();
        assert_eq!(sum.canonical_lexical(), "P1M");
        assert_eq!(sum.datatype(), XsdDatatype::Duration);
    }

    /// The group inverse: negating both components together, and the round trip
    /// back through a second negation.
    #[test]
    fn unary_minus_negates_both_components() {
        let d = ymd(XsdDatatype::YearMonthDuration, "P1Y2M");
        let negated = negate_duration(&d).unwrap();
        assert_eq!(negated.canonical_lexical(), "-P1Y2M");
        assert_eq!(negated.datatype(), XsdDatatype::YearMonthDuration);

        let round_tripped = negate_duration(&negated).unwrap();
        assert_eq!(round_tripped.canonical_lexical(), d.canonical_lexical());
        assert_eq!(round_tripped.datatype(), d.datatype());
    }

    /// `multiply_duration`/`divide_duration` round the months component (ties
    /// toward positive infinity, `round_decimal_to_i64`) rather than truncating —
    /// and the documented consequence that rounding makes `(d ÷ 2) × 2` NOT an
    /// inverse for an odd month count.
    #[test]
    fn duration_scale_rounds_months_not_truncates() {
        let one_month = ymd(XsdDatatype::YearMonthDuration, "P1M");
        let half = "0.5".parse::<Decimal>().unwrap();
        // 1 month * 0.5 = 0.5, rounds to 1 (ties toward +infinity) => "P1M".
        assert_eq!(
            multiply_duration(&one_month, &half)
                .unwrap()
                .canonical_lexical(),
            "P1M"
        );
        let one_half = "1.5".parse::<Decimal>().unwrap();
        // 1 month * 1.5 = 1.5, rounds to 2 (ties toward +infinity) => "P2M".
        assert_eq!(
            multiply_duration(&one_month, &one_half)
                .unwrap()
                .canonical_lexical(),
            "P2M"
        );

        // Documented non-inverse: (P1M ÷ 2) × 2 rounds 1 month / 2 = 0.5 up to 1
        // month at the division step, so multiplying that back by 2 gives P2M, not
        // the original P1M.
        let two = Decimal::from_parts(2, 0);
        let halved = divide_duration(&one_month, &two).unwrap();
        let doubled = multiply_duration(&halved, &two).unwrap();
        assert_eq!(doubled.canonical_lexical(), "P2M");
        assert_ne!(doubled.canonical_lexical(), one_month.canonical_lexical());
    }

    /// `divide_durations` dispatches on VALUE commensurability, not on declared
    /// tags — three assertions, because a same-tag-only test cannot distinguish
    /// value-based dispatch from a wrong tag-gated implementation that happens to
    /// pass it verbatim.
    #[test]
    fn divide_durations_is_commensurability_not_tags() {
        // Same tag, commensurable (both purely months-shaped).
        let one_year = ymd(XsdDatatype::Duration, "P1Y");
        let one_month = ymd(XsdDatatype::Duration, "P1M");
        assert_eq!(
            divide_durations(&one_year, &one_month)
                .unwrap()
                .canonical_lexical(),
            "12"
        );

        // Cross tag, value-commensurable (both purely seconds-shaped) — must
        // succeed despite the differing declared tags.
        let thirty_days = ymd(XsdDatatype::Duration, "P30D");
        let one_day = ymd(XsdDatatype::DayTimeDuration, "P1D");
        assert_eq!(
            divide_durations(&thirty_days, &one_day)
                .unwrap()
                .canonical_lexical(),
            "30"
        );

        // Same tag, value-incommensurable (months vs. seconds) — must fail even
        // though the declared tags agree.
        let one_year = ymd(XsdDatatype::Duration, "P1Y");
        let one_day = ymd(XsdDatatype::Duration, "P1D");
        assert!(matches!(
            divide_durations(&one_year, &one_day),
            Err(XsdError::Indeterminate {
                reason: "incommensurable duration operands"
            })
        ));
    }

    /// A quotient whose scale-18 intermediate overflows `i128` but whose value is
    /// representable is answered exactly: one day over one attosecond is
    /// `86400 × 10^18`, although `86400 × 10^36` (the dividend scaled to align an
    /// 18-digit divisor) is past `i128`. The 256-bit intermediate of
    /// `decimal_div_raw` forms it; only a quotient whose integer part exceeds
    /// `i128` is refused, as `numeric`'s division tests pin.
    #[test]
    fn decimal_div_past_the_scaled_intermediate_is_exact() {
        let one_day = ymd(XsdDatatype::DayTimeDuration, "P1D");
        let attosecond = ymd(XsdDatatype::DayTimeDuration, "PT0.000000000000000001S");
        let ratio = divide_durations(&one_day, &attosecond).expect("representable");
        assert_eq!(ratio.canonical_lexical(), "86400000000000000000000");
    }

    #[test]
    fn duration_multiply_and_divide() {
        let d = ymd(XsdDatatype::DayTimeDuration, "PT1H");
        let two = Decimal::from_parts(2, 0);
        assert_eq!(
            multiply_duration(&d, &two).unwrap().canonical_lexical(),
            "PT2H"
        );
        assert_eq!(
            divide_duration(&d, &two).unwrap().canonical_lexical(),
            "PT30M"
        );

        // yearMonthDuration multiply rounds to the nearest whole month.
        let ym = ymd(XsdDatatype::YearMonthDuration, "P1M"); // 1 month
        let three = Decimal::from_parts(3, 0);
        assert_eq!(multiply_duration(&ym, &three).unwrap().months(), 3);
        let half = "0.5".parse::<Decimal>().unwrap();
        // 1 month * 0.5 = 0.5, rounds to 1 (ties toward +infinity).
        assert_eq!(multiply_duration(&ym, &half).unwrap().months(), 1);
    }

    /// `round_decimal_to_i64`'s "ties toward positive infinity" rule (mirroring
    /// `fn:round`, XPath F&O §4.4.5 — see that function's doc comment), pinned on
    /// the NEGATIVE side: `duration_multiply_and_divide` above only exercises a
    /// positive tie (`0.5 → 1`), which cannot distinguish "round half away from
    /// zero" from "round half toward positive infinity" — the two rules agree for
    /// every positive tie and disagree for every negative one. `-0.5`/`-1.5`/`-2.5`
    /// round to `0`/`-1`/`-2` (toward +infinity, i.e. AWAY from what "round half
    /// away from zero" would give: `-1`/`-2`/`-3`).
    #[test]
    fn year_month_duration_multiply_rounds_negative_ties_toward_positive_infinity() {
        let half = "0.5".parse::<Decimal>().unwrap();

        let neg1 = ymd(XsdDatatype::YearMonthDuration, "-P1M");
        assert_eq!(multiply_duration(&neg1, &half).unwrap().months(), 0);

        let neg3 = ymd(XsdDatatype::YearMonthDuration, "-P3M");
        assert_eq!(multiply_duration(&neg3, &half).unwrap().months(), -1);

        let neg5 = ymd(XsdDatatype::YearMonthDuration, "-P5M");
        assert_eq!(multiply_duration(&neg5, &half).unwrap().months(), -2);
    }

    /// Same negative-tie rule, reached through `divide_duration` rather than
    /// `multiply_duration` — a different call site of the same
    /// `round_decimal_to_i64` helper.
    #[test]
    fn year_month_duration_divide_rounds_negative_ties_toward_positive_infinity() {
        let two = Decimal::from_parts(2, 0);
        // -1 month / 2 = -0.5 → 0, not -1.
        let neg1 = ymd(XsdDatatype::YearMonthDuration, "-P1M");
        assert_eq!(divide_duration(&neg1, &two).unwrap().months(), 0);
        // -3 months / 2 = -1.5 → -1, not -2.
        let neg3 = ymd(XsdDatatype::YearMonthDuration, "-P3M");
        assert_eq!(divide_duration(&neg3, &two).unwrap().months(), -1);
    }

    #[test]
    fn duration_divide_by_zero_is_error() {
        let d = ymd(XsdDatatype::DayTimeDuration, "PT1H");
        let zero = Decimal::from_parts(0, 0);
        assert!(matches!(
            divide_duration(&d, &zero),
            Err(XsdError::DivisionByZero { .. })
        ));
    }

    #[test]
    fn day_time_duration_divided_by_day_time_duration() {
        let a = ymd(XsdDatatype::DayTimeDuration, "PT1H");
        let b = ymd(XsdDatatype::DayTimeDuration, "PT30M");
        let q = divide_day_time_durations(&a, &b).unwrap();
        assert_eq!(q.canonical_lexical(), "2");

        let zero = ymd(XsdDatatype::DayTimeDuration, "PT0S");
        assert!(matches!(
            divide_day_time_durations(&a, &zero),
            Err(XsdError::DivisionByZero { .. })
        ));
    }

    #[test]
    fn year_month_duration_divided_by_year_month_duration() {
        let a = ymd(XsdDatatype::YearMonthDuration, "P1Y");
        let b = ymd(XsdDatatype::YearMonthDuration, "P6M");
        let q = divide_year_month_durations(&a, &b).unwrap();
        assert_eq!(q.canonical_lexical(), "2");
    }

    // ── Component accessors ────────────────────────────────────────────────────────

    #[test]
    fn duration_component_accessors() {
        let d = parse_duration(XsdDatatype::Duration, "P1Y2M3DT4H5M6S").unwrap();
        assert_eq!(d.months(), 14); // 1*12 + 2
        // 3 days + 4h + 5m + 6s = 259200 + 14400 + 300 + 6 = 273906
        assert_eq!(d.seconds().canonical_lexical(), "273906");
    }
}
