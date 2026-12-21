// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Authenticate a complete two-level directory or its deciding paths.

use super::super::{DescriptorBlock, DescriptorRef, query::DescriptorInspection};
use super::{
    CertifiedPages, PageFamily, PageKey, PageRecord, SnapshotError, SnapshotRangeInput,
    SnapshotReader, push,
};
use crate::v2::fields::Fields;
use crate::v2::snapshot::catalog::parse_page_location;

// Admit only endpoint types ordered by this exact P3 key. The evaluator
// handles promoted, timezone-free and higher precision bounds in full.
fn endpoint(kind: u64, value: &purrdf_xsd::XsdValue) -> Option<[u8; 17]> {
    use crate::v2::summary::{Typed, ordered_key};
    use purrdf_xsd::{XsdValue, temporal::days_from_civil};

    let typed = match (kind, value) {
        (1, XsdValue::Boolean(b)) => Typed::Boolean(*b),
        (2, XsdValue::Integer { value, .. }) => {
            Typed::Unsigned(u64::try_from(value.as_i128()?).ok()?)
        }
        (3, XsdValue::Integer { value, .. }) => {
            let number = value.as_i128()?;
            let bound = 1_i128 << 64;
            if !(-bound..bound).contains(&number) {
                return None;
            }
            Typed::Integer(number)
        }
        (4, XsdValue::DateTime(dt)) => {
            let seconds = dt.second_ref();
            let scale = 9_u32.checked_sub(seconds.scale())?;
            let nanos = seconds
                .unscaled()
                .as_i128()?
                .checked_mul(10_i128.pow(scale))?;
            let day = days_from_civil(dt.year(), dt.month(), dt.day());
            let minute = i128::from(dt.hour()) * 60 + i128::from(dt.minute())
                - i128::from(dt.timezone_minutes()?);
            let whole = day * 86_400 + minute * 60 + nanos / 1_000_000_000;
            Typed::Time(
                i128::from(i64::try_from(whole).ok()?),
                u64::try_from(nanos % 1_000_000_000).ok()?,
            )
        }
        _ => return None,
    };
    ordered_key(typed)
}

impl PageFamily {
    fn header(f: &mut Fields<'_>) -> Result<Self, SnapshotError> {
        f.record(5)?;
        if f.text()? != "pages" {
            return Err(SnapshotError::Structure);
        }
        let family = match (f.uint()?, f.uint()?, f.array()?) {
            (1, 2, 0) => Self::Labels,
            (2, 2, 0) => Self::Tokens,
            (3, 2, 3) => Self::Statistics(f.uint()?, f.uint()?, f.uint()?),
            (5, 1, 2) => Self::Domains(f.uint()?, f.uint()?),
            (6, 1, 3) => Self::Values(f.uint()?, f.uint()?, f.uint()?),
            (7, 1, 2) => Self::Paths(f.uint()?, f.uint()?),
            _ => return Err(SnapshotError::Structure),
        };
        match family {
            Self::Labels
            | Self::Tokens
            | Self::Statistics(_, 1.., 1..=64)
            | Self::Values(_, 1.., 1..=4)
            | Self::Domains(_, 1..)
            | Self::Paths(_, 1..) => Ok(family),
            _ => Err(SnapshotError::Structure),
        }
    }

    /// A conservative ordered object range for this value family. Return
    /// no filter if either endpoint needs a different comparison law.
    /// Bounds include equality and every lexical residual. Apply the exact
    /// expression, including strict inequalities, to the resulting rows.
    #[must_use]
    pub fn value_filter(
        self,
        range: purrdf_core::AnnotationValueRange<'_>,
    ) -> Option<PageFilter<'static>> {
        let Self::Values(_, _, kind @ 1..=4) = self else {
            return None;
        };
        let bound = |byte: u8| {
            let mut key = [byte; 17];
            key[0] = kind as u8;
            key
        };
        let low = match range.lower {
            Some(b) => endpoint(kind, b.value)?,
            None => bound(0),
        };
        let high = match range.upper {
            Some(b) => endpoint(kind, b.value)?,
            None => bound(255),
        };
        (low <= high).then_some(PageFilter::Values(low, high))
    }
}

/// Restrict a certified scan to a key interval. Text operands are already
/// normalized. Use all records when the requested comparison needs promotion.
#[derive(Clone, Copy, Debug)]
pub enum PageFilter<'a> {
    /// All rows, including every statistics or reachability record.
    All,
    /// Prefix of the normalized label key.
    Prefix(&'a str),
    /// One complete lowercase token.
    Token(&'a str),
    /// Role and bound dictionary rank.
    Domain(u64, u64),
    /// Inclusive P5 value-key range. Every residual is included.
    Values([u8; 17], [u8; 17]),
}

impl PageFilter<'_> {
    fn check(self, family: PageFamily) -> Result<(), SnapshotError> {
        match (self, family) {
            (Self::All, _)
            | (Self::Prefix(_), PageFamily::Labels)
            | (Self::Token(_), PageFamily::Tokens)
            | (Self::Domain(1 | 2, 1..), PageFamily::Domains(..)) => Ok(()),
            (Self::Values(a, b), PageFamily::Values(_, _, kind))
                if a <= b && u64::from(a[0]) == kind && a[0] == b[0] =>
            {
                Ok(())
            }
            _ => Err(SnapshotError::Selector),
        }
    }
    fn intersects(self, first: &PageKey, last: &PageKey) -> bool {
        match (self, first, last) {
            (Self::All, _, _) => true,
            (Self::Prefix(prefix), PageKey::Text(a, _), PageKey::Text(b, _)) => {
                b.as_str() >= prefix && (a.as_str() <= prefix || a.starts_with(prefix))
            }
            (Self::Token(token), PageKey::Text(a, _), PageKey::Text(b, _)) => {
                a.as_str() <= token && b.as_str() >= token
            }
            (Self::Domain(role, rank), a, b) => {
                let key = PageKey::Domain(role, rank);
                *a <= key && key <= *b
            }
            (Self::Values(lo, hi), PageKey::Value(a, ..), PageKey::Value(b, ..)) => {
                *a == [0; 17] || (*a <= hi && lo <= *b)
            }
            _ => false,
        }
    }
}

fn string(f: &mut Fields<'_>) -> Result<String, SnapshotError> {
    let s = f.text()?;
    let mut copy = String::new();
    copy.try_reserve_exact(s.len())?;
    copy.push_str(s);
    Ok(copy)
}

struct Span {
    first: PageKey,
    last: PageKey,
    location: super::SnapshotLocation,
}

// P10 §8.2 reserves zero for the default graph. Term IDs in rows
// and directory fences use the same one-based dictionary.
fn term_rank(f: &mut Fields<'_>) -> Result<u64, SnapshotError> {
    Ok(f.positive(crate::v2::MalformedReason::OutOfRange)?.get())
}

// Zero names the default graph but never a subject in a domain row or fence.
#[test]
fn domain_keys_require_a_term_even_before_certification() {
    let family = PageFamily::Domains(0, 1);
    for fence in [false, true] {
        assert!(
            family
                .record(&mut Fields::new(&[0x82, 1, 0]), fence)
                .is_err()
        );
        assert_eq!(
            family
                .record(&mut Fields::new(&[0x82, 1, 1]), fence)
                .unwrap()
                .key,
            PageKey::Domain(1, 1)
        );
    }
}

impl PageFamily {
    fn record(self, f: &mut Fields<'_>, fence: bool) -> Result<PageRecord, SnapshotError> {
        let width = f.array()?;
        let mut label = None;
        let key = match self {
            Self::Labels | Self::Tokens => {
                let display = self == Self::Labels && !fence;
                if width != 2 + u64::from(display) {
                    return Err(SnapshotError::Structure);
                }
                let key = PageKey::Text(string(f)?, term_rank(f)?);
                if display {
                    label = Some(string(f)?);
                }
                key
            }
            Self::Statistics(..) => match (f.uint()?, width) {
                (1, 4) => PageKey::Totals(f.uint()?, f.uint()?, f.uint()?),
                (2, 3) => PageKey::Frequency(term_rank(f)?, f.uint()?),
                (3, 3) => {
                    let mut list = Vec::new();
                    for _ in 0..f.array()? {
                        let rank = term_rank(f)?;
                        if list.last().is_some_and(|&prev| prev >= rank) {
                            return Err(SnapshotError::Structure);
                        }
                        push(&mut list, rank)?;
                    }
                    if list.is_empty() {
                        return Err(SnapshotError::Structure);
                    }
                    PageKey::Predicates(list, f.uint()?)
                }
                _ => return Err(SnapshotError::Structure),
            },
            Self::Domains(..) if width == 2 => match f.uint()? {
                role @ (1 | 2) => PageKey::Domain(role, term_rank(f)?),
                _ => return Err(SnapshotError::Structure),
            },
            Self::Values(..) if width == 3 => {
                PageKey::Value(*f.fixed_bytes()?, term_rank(f)?, term_rank(f)?)
            }
            Self::Paths(..) => match (f.uint()?, width) {
                (1, 3) => PageKey::Component(term_rank(f)?, term_rank(f)?),
                (2, 3) => PageKey::Edge(term_rank(f)?, term_rank(f)?),
                (3, 2) => PageKey::Cycle(term_rank(f)?),
                _ => return Err(SnapshotError::Structure),
            },
            _ => return Err(SnapshotError::Structure),
        };
        Ok(PageRecord { key, label })
    }

    fn children(
        self,
        block: &DescriptorBlock,
        parent: Option<&Span>,
    ) -> Result<Vec<Span>, SnapshotError> {
        let mut f = Fields::new(block.body());
        if parent.is_some() {
            f.record(2)?;
            if f.text()? != "runs" {
                return Err(SnapshotError::Structure);
            }
        } else if Self::header(&mut f)? != self {
            return Err(SnapshotError::Structure);
        }
        let n = f.array()?;
        if n > 64 || (parent.is_some() && n == 0) {
            return Err(SnapshotError::Structure);
        }
        let mut spans = Vec::new();
        for _ in 0..n {
            f.record(3)?;
            let first = self.record(&mut f, true)?.key;
            let last = self.record(&mut f, true)?.key;
            if first > last || spans.last().is_some_and(|prev: &Span| prev.last >= first) {
                return Err(SnapshotError::Structure);
            }
            let location = parse_page_location(&mut f, block.location.start)?;
            push(
                &mut spans,
                Span {
                    first,
                    last,
                    location,
                },
            )?;
        }
        f.finish()?;
        if let Some(span) = parent
            && (spans.first().is_none_or(|s| s.first != span.first)
                || spans.last().is_none_or(|s| s.last != span.last))
        {
            return Err(SnapshotError::Structure);
        }
        Ok(spans)
    }

    pub(super) fn walk<R: SnapshotRangeInput>(
        self,
        reader: &mut SnapshotReader<R>,
        root: &DescriptorBlock,
        filter: PageFilter<'_>,
        mut visit: impl FnMut(PageRecord) -> Result<(), SnapshotError>,
    ) -> Result<(), SnapshotError> {
        filter.check(self)?;
        for index in self.children(root, None)? {
            if !filter.intersects(&index.first, &index.last) {
                continue;
            }
            let runs = root.child_at(reader, index.location)?;
            for leaf in self.children(&runs, Some(&index))? {
                if !filter.intersects(&leaf.first, &leaf.last) {
                    continue;
                }
                let block = runs.child_at(reader, leaf.location)?;
                let mut f = Fields::new(block.body());
                f.record(2)?;
                if f.text()? != "rows" {
                    return Err(SnapshotError::Structure);
                }
                let n = f.array()?;
                let mut previous: Option<PageRecord> = None;
                for i in 0..n {
                    let row = self.record(&mut f, false)?;
                    if i == 0 && row.key != leaf.first
                        || row.key > leaf.last
                        || previous.as_ref().is_some_and(|prev| prev.key >= row.key)
                    {
                        return Err(SnapshotError::Structure);
                    }
                    if let Some(prior) = previous.replace(row)
                        && filter.intersects(&prior.key, &prior.key)
                    {
                        visit(prior)?;
                    }
                }
                f.finish()?;
                let last = previous.ok_or(SnapshotError::Structure)?;
                if last.key != leaf.last {
                    return Err(SnapshotError::Structure);
                }
                if filter.intersects(&last.key, &last.key) {
                    visit(last)?;
                }
            }
        }
        Ok(())
    }
}

impl DescriptorRef {
    /// Check the grammar and fences of a paged payload without a coverage
    /// certificate. A well-formed tree supplies no evidence for exclusion.
    /// Other descriptor grammars return an unsupported inspection.
    ///
    /// # Errors
    /// Returns a selector error for another root, a malformed tree error,
    /// or the original extent, storage or transport failure.
    pub fn inspect_uncertified_pages<R: SnapshotRangeInput>(
        self,
        reader: &mut SnapshotReader<R>,
        root: &DescriptorBlock,
    ) -> Result<DescriptorInspection, SnapshotError> {
        if super::policy(self.kind, self.revision).is_none() {
            return Ok(DescriptorInspection::Unsupported);
        }
        if root.depth != 0 || root.location != self.payload {
            return Err(SnapshotError::Selector);
        }
        let family = PageFamily::header(&mut Fields::new(root.body()))?;
        if family.codes() != (self.kind, self.revision) {
            return Err(SnapshotError::Structure);
        }
        family.walk(reader, root, PageFilter::All, |_| Ok(()))?;
        Ok(DescriptorInspection::Advisory)
    }
}

impl CertifiedPages {
    /// Check a positive-length path in this graph and predicate. Swap
    /// endpoints for the inverse direction. A candidate still requires a
    /// source witness. Evaluate zero-length alternatives separately.
    ///
    /// # Errors
    /// Returns the errors of [`Self::scan`], a selector error for another
    /// family, invalid ranks or a storage failure. The record limit covers
    /// all node, component edge and cycle rows.
    pub fn positive_path_candidate<R: SnapshotRangeInput>(
        self,
        reader: &mut SnapshotReader<R>,
        root: &DescriptorBlock,
        from: u64,
        to: u64,
        limit: usize,
    ) -> Result<bool, SnapshotError> {
        if !matches!(self.family, PageFamily::Paths(..)) || from == 0 || to == 0 {
            return Err(SnapshotError::Selector);
        }
        let rows = self.scan(reader, root, PageFilter::All, limit)?;
        let mut source = None;
        let mut target = None;
        let mut graph = crate::FastMap::<u64, Vec<u64>>::default();
        for row in &rows {
            match row.key {
                PageKey::Component(n, c) => {
                    if n == from {
                        source = Some(c);
                    }
                    if n == to {
                        target = Some(c);
                    }
                }
                PageKey::Edge(c, d) => {
                    graph.try_reserve(1)?;
                    push(graph.entry(c).or_default(), d)?;
                }
                PageKey::Cycle(_) => {}
                _ => return Err(SnapshotError::Structure),
            }
        }
        let (Some(start), Some(goal)) = (source, target) else {
            return Ok(false);
        };
        if start == goal {
            return Ok(from != to || rows.iter().any(|r| r.key == PageKey::Cycle(start)));
        }
        let mut pending = Vec::new();
        push(&mut pending, start)?;
        while let Some(next) = pending.pop() {
            // Consuming a component's edges bounds the traversal even
            // when several paths converge at that component.
            if let Some(edges) = graph.remove(&next) {
                for dest in edges {
                    if dest == goal {
                        return Ok(true);
                    }
                    push(&mut pending, dest)?;
                }
            }
        }
        Ok(false)
    }

    /// Read all deciding pages under the certified payload pin. Supply the
    /// root returned by descriptor admission and check the scope against
    /// the current selection before applying an exclusion.
    ///
    /// # Errors
    /// Returns a selector mismatch for a different root or incompatible
    /// filter. Missing or over-budget pages preserve their exact locations.
    /// Returns malformed pages, storage errors and transport failures.
    pub fn scan<R: SnapshotRangeInput>(
        self,
        reader: &mut SnapshotReader<R>,
        root: &DescriptorBlock,
        filter: PageFilter<'_>,
        limit: usize,
    ) -> Result<Vec<PageRecord>, SnapshotError> {
        let mut rows = Vec::new();
        self.visit(reader, root, filter, limit, |row| {
            push(&mut rows, row).map_err(SnapshotError::from)
        })?;
        Ok(rows)
    }

    /// Visit matching records in key order under the same scope and limit
    /// as [`Self::scan`]. Discard partial results on any error. Only a
    /// complete traversal can support an exclusion.
    ///
    /// # Errors
    /// Returns the errors of [`Self::scan`] or the first visitor error.
    pub fn visit<R: SnapshotRangeInput>(
        self,
        reader: &mut SnapshotReader<R>,
        root: &DescriptorBlock,
        filter: PageFilter<'_>,
        limit: usize,
        mut visit: impl FnMut(PageRecord) -> Result<(), SnapshotError>,
    ) -> Result<(), SnapshotError> {
        if root.depth != 0
            || root.location.digest != self.scope.payload
            || root.location.decoded != self.entry.descriptor.payload.decoded
        {
            return Err(SnapshotError::Selector);
        }
        let mut remaining = limit;
        self.family.walk(reader, root, filter, |row| {
            remaining = remaining
                .checked_sub(1)
                .ok_or(SnapshotError::DescriptorCapacity(root.location))?;
            visit(row)
        })
    }
}
