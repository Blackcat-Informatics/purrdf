// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Authenticate a complete two-level directory or its deciding paths.

use super::super::DescriptorBlock;
use super::{
    CertifiedPages, PageFamily, PageKey, PageRecord, SnapshotError, SnapshotRangeInput,
    SnapshotReader, push,
};
use crate::v2::fields::Fields;
use crate::v2::snapshot::catalog::parse_page_location;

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
                let key = PageKey::Text(string(f)?, f.uint()?);
                if display {
                    label = Some(string(f)?);
                }
                key
            }
            Self::Statistics(..) => match (f.uint()?, width) {
                (1, 4) => PageKey::Totals(f.uint()?, f.uint()?, f.uint()?),
                (2, 3) => PageKey::Frequency(f.uint()?, f.uint()?),
                (3, 3) => {
                    let mut list = Vec::new();
                    for _ in 0..f.array()? {
                        let rank = f.uint()?;
                        if rank == 0 || list.last().is_some_and(|&prev| prev >= rank) {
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
                role @ (1 | 2) => PageKey::Domain(role, f.uint()?),
                _ => return Err(SnapshotError::Structure),
            },
            Self::Values(..) if width == 3 => {
                PageKey::Value(*f.fixed_bytes()?, f.uint()?, f.uint()?)
            }
            Self::Paths(..) => match (f.uint()?, width) {
                (1, 3) => PageKey::Component(f.uint()?, f.uint()?),
                (2, 3) => PageKey::Edge(f.uint()?, f.uint()?),
                (3, 2) => PageKey::Cycle(f.uint()?),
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
        } else {
            let (kind, revision) = self.codes();
            f.record(5)?;
            if f.text()? != "pages"
                || f.uint()? != u64::from(kind)
                || f.uint()? != u64::from(revision)
            {
                return Err(SnapshotError::Structure);
            }
            let (params, len) = self.parameters();
            f.record(len as u64)?;
            for value in &params[..len] {
                if f.uint()? != *value {
                    return Err(SnapshotError::Structure);
                }
            }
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
        if root.depth != 0
            || root.location.digest != self.scope.payload
            || root.location.decoded != self.entry.descriptor.payload.decoded
        {
            return Err(SnapshotError::Selector);
        }
        let mut rows = Vec::new();
        self.family.walk(reader, root, filter, |row| {
            if rows.len() == limit {
                return Err(SnapshotError::DescriptorCapacity(root.location));
            }
            push(&mut rows, row)?;
            Ok(())
        })?;
        Ok(rows)
    }
}
