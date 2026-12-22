// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use core::num::NonZeroU64;

use super::fields::{Fields, push};
use super::terms::read_enum;
use super::{
    ContentError, FrameCheck, FrameEnvelope, FrameField, FrameType, LinkState, MalformedReason,
    PayloadState, WireError,
};
use crate::FastSet;

/// Ordering claimed by a row frame with graph runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowOrder {
    /// The rows claim canonical order.
    Canonical,
    /// The frame makes no ordering claim.
    Unordered,
}

/// A decoded row of term IDs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Row {
    /// Subject, predicate and object IDs, with an optional named graph ID.
    Quad([u64; 3], Option<u64>),
    /// Reifier and triple term IDs, with an optional named graph ID.
    ReifierBinding([u64; 2], Option<u64>),
    /// Reifier, predicate and object IDs, multiplicity and optional graph ID.
    Annotation([u64; 3], NonZeroU64, Option<u64>),
    /// The ID of an explicitly declared empty named graph.
    EmptyGraph(u64),
}

/// Rows obtained from an admitted column payload.
#[derive(Debug)]
#[non_exhaustive]
pub struct DecodedRows {
    /// The claimed order when the frame carries one.
    pub order: Option<RowOrder>,
    /// A canonical declaration conflicts with the rows or their graph runs.
    pub declared_order_violated: bool,
    /// Rows in wire order, with term IDs awaiting resolution.
    pub rows: Vec<Row>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) struct OrderKey(Option<u64>, [u64; 3]);

impl Row {
    pub(super) const fn graph_id(self) -> Option<u64> {
        self.order_key().0
    }

    pub(super) const fn order_key(self) -> OrderKey {
        match self {
            Self::Quad([s, p, o], graph) => OrderKey(graph, [p, o, s]),
            Self::ReifierBinding([reifier, triple], graph) => OrderKey(graph, [reifier, triple, 0]),
            Self::Annotation(terms, _, graph) => OrderKey(graph, terms),
            Self::EmptyGraph(graph) => OrderKey(Some(graph), [0; 3]),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Quad,
    ReifierBinding,
    Annotation,
    EmptyGraph,
}

impl Kind {
    const fn deltas(self) -> usize {
        match self {
            Self::Quad | Self::ReifierBinding => 2,
            Self::Annotation => 4,
            Self::EmptyGraph => 1,
        }
    }

    fn row(self, graph: Option<u64>, predicate: Option<u64>, value: impl Fn(usize) -> u64) -> Row {
        match self {
            Self::Quad => Row::Quad(
                [
                    value(1),
                    predicate.expect("admitted predicate runs"),
                    value(0),
                ],
                graph,
            ),
            Self::ReifierBinding => Row::ReifierBinding([value(0), value(1)], graph),
            Self::Annotation => Row::Annotation(
                [value(0), value(1), value(2)],
                NonZeroU64::new(value(3)).expect("admitted annotation multiplicity"),
                graph,
            ),
            Self::EmptyGraph => Row::EmptyGraph(value(0)),
        }
    }
}

/// The admitted content record of a row frame.
#[derive(Clone, Copy, Debug)]
pub struct RowHeader {
    kind: Kind,
    registry: NonZeroU64,
    /// Declared order when the frame carries one.
    pub order: Option<RowOrder>,
    /// Declared row count.
    pub count: NonZeroU64,
}

/// Boundaries of the admitted graph, predicate and delta fields in a row payload.
#[derive(Clone, Copy, Debug)]
pub(in crate::v2) struct RowLayout {
    header: RowHeader,
    boundaries: [usize; 7],
}

impl RowLayout {
    pub(in crate::v2) const fn frame_type(self) -> FrameType {
        match self.header.kind {
            Kind::Quad => FrameType::Quads,
            Kind::ReifierBinding => FrameType::ReifierBindings,
            Kind::Annotation => FrameType::Annotations,
            Kind::EmptyGraph => FrameType::EmptyGraphs,
        }
    }

    pub(in crate::v2) const fn count(self) -> u64 {
        self.header.count.get()
    }

    /// Walk the rows of the same verified payload in wire order.
    pub(in crate::v2) fn walk(self, payload: &[u8]) -> Result<RowWalk<'_>, ContentError> {
        let mut ranges = self.boundaries.windows(2);
        let mut field = || {
            let bounds = ranges.next().expect("a row header has at most six fields");
            let bytes = payload
                .get(bounds[0]..bounds[1])
                .ok_or_else(|| WireError::new(MalformedReason::WrongLength, bounds[0]))?;
            let mut fields = Fields::new(bytes);
            fields.array()?;
            Ok::<_, ContentError>(fields)
        };
        let graphs = (self.header.kind != Kind::EmptyGraph)
            .then(&mut field)
            .transpose()?
            .map(RunCursor::new);
        let predicates = (self.header.kind == Kind::Quad)
            .then(&mut field)
            .transpose()?
            .map(RunCursor::new);
        let mut columns = [None, None, None, None];
        for (index, column) in columns
            .iter_mut()
            .enumerate()
            .take(self.header.kind.deltas())
        {
            *column = Some(DeltaCursor {
                fields: field()?,
                current: 0,
                positive: self.header.kind == Kind::Annotation && index == 3,
            });
        }
        Ok(RowWalk {
            header: self.header,
            remaining: self.header.count.get(),
            graphs,
            predicates,
            columns,
        })
    }
}

/// A row at a time over admitted graph runs and delta columns.
pub(in crate::v2) struct RowWalk<'a> {
    header: RowHeader,
    remaining: u64,
    graphs: Option<RunCursor<'a, Option<u64>>>,
    predicates: Option<RunCursor<'a, u64>>,
    columns: [Option<DeltaCursor<'a>>; 4],
}

impl RowWalk<'_> {
    fn next_row(&mut self) -> Result<Row, ContentError> {
        let registry = self.header.registry;
        let graph = self
            .graphs
            .as_mut()
            .map(|cursor| cursor.next(|fields| graph_name(fields, registry)))
            .transpose()?
            .flatten();
        let predicate = self
            .predicates
            .as_mut()
            .map(|cursor| cursor.next(|fields| Ok(fields.uint()?)))
            .transpose()?;
        let mut values = [0; 4];
        for (value, column) in values.iter_mut().zip(self.columns.iter_mut().flatten()) {
            *value = column.next()?;
        }
        Ok(self
            .header
            .kind
            .row(graph, predicate, |index| values[index]))
    }
}

impl Iterator for RowWalk<'_> {
    type Item = Result<Row, ContentError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining == 0 {
            return None;
        }
        self.remaining -= 1;
        let row = self.next_row();
        if row.is_err() {
            self.remaining = 0;
        }
        Some(row)
    }
}

impl RowHeader {
    pub(super) fn inspect(
        envelope: &FrameEnvelope<'_>,
        frame: &FrameCheck<'_>,
        registry: NonZeroU64,
    ) -> Option<Result<Self, ContentError>> {
        if frame.malformed.is_some()
            || frame.link.state == LinkState::Broken
            || !matches!(frame.payload.state, PayloadState::Verified(_))
        {
            return None;
        }
        Self::read_verified(
            frame.kind?,
            envelope.read_field(FrameField::Content),
            registry,
        )
    }

    pub(super) fn read_verified(
        kind: FrameType,
        mut fields: Fields<'_>,
        registry: NonZeroU64,
    ) -> Option<Result<Self, ContentError>> {
        let kind = match kind {
            FrameType::Quads => Kind::Quad,
            FrameType::ReifierBindings => Kind::ReifierBinding,
            FrameType::Annotations => Kind::Annotation,
            FrameType::EmptyGraphs => Kind::EmptyGraph,
            _ => return None,
        };
        Some(Self::read(kind, &mut fields, registry))
    }

    fn read(
        kind: Kind,
        fields: &mut Fields<'_>,
        registry: NonZeroU64,
    ) -> Result<Self, ContentError> {
        let order = if kind == Kind::EmptyGraph {
            fields.record(1)?;
            None
        } else {
            fields.record(2)?;
            Some(if read_enum(fields, 2, registry)? == 1 {
                RowOrder::Canonical
            } else {
                RowOrder::Unordered
            })
        };
        let count = fields.positive(MalformedReason::OutOfRange)?;
        Ok(Self {
            kind,
            registry,
            order,
            count,
        })
    }

    /// Decode the graph runs and columns of the verified payload.
    ///
    /// # Errors
    /// Returns the first payload grammar or count violation or a host
    /// reservation failure.
    pub fn decode(self, payload: &[u8]) -> Result<DecodedRows, ContentError> {
        self.decode_with_layout(payload).map(|(rows, _)| rows)
    }

    /// Decode rows and locate their admitted fields for later comparison.
    pub(in crate::v2) fn decode_with_layout(
        self,
        payload: &[u8],
    ) -> Result<(DecodedRows, RowLayout), ContentError> {
        let mut fields = Fields::new(payload);
        let graph_column = self.kind != Kind::EmptyGraph;
        let predicate_runs = self.kind == Kind::Quad;
        let delta_columns = self.kind.deltas();
        fields.record(
            (delta_columns + usize::from(graph_column) + usize::from(predicate_runs)) as u64,
        )?;
        let mut boundaries = [0; 7];
        boundaries[0] = fields.offset();
        let mut next_boundary = 1;
        let mut record_end = |offset| {
            boundaries[next_boundary] = offset;
            next_boundary += 1;
        };
        let graphs = graph_column
            .then(|| {
                let runs = Runs::read(&mut fields, |reader| graph_name(reader, self.registry))?;
                record_end(fields.offset());
                Ok::<_, ContentError>(runs)
            })
            .transpose()?;
        let predicates = predicate_runs
            .then(|| {
                let runs = Runs::read(&mut fields, |reader| Ok(reader.uint()?))?;
                record_end(fields.offset());
                Ok::<_, ContentError>(runs)
            })
            .transpose()?;
        let mut columns = Vec::new();
        columns.try_reserve_exact(delta_columns)?;
        for index in 0..delta_columns {
            columns.push(Column::read(
                &mut fields,
                self.kind == Kind::Annotation && index == 3,
            )?);
            record_end(fields.offset());
        }
        fields.finish()?;
        let count = self.count.get();
        if let Some(graphs) = &graphs {
            graphs.check(count)?;
        }
        for column in &columns {
            check_count(column.values.len() as u128, count, column.offset)?;
        }
        if let Some(predicates) = &predicates {
            predicates.check(count)?;
        }
        let rows = self.materialize(graphs, predicates, &columns)?;
        if self.kind == Kind::Annotation {
            let mut keys = FastSet::default();
            keys.try_reserve(rows.len())?;
            if rows.iter().any(|row| !keys.insert(row.order_key())) {
                return Err(WireError::new(MalformedReason::UnorderedOrRepeated, 0).into());
            }
        }
        let declared_order_violated = self.order == Some(RowOrder::Canonical)
            && rows
                .windows(2)
                .any(|pair| pair[0].order_key() >= pair[1].order_key());
        Ok((
            DecodedRows {
                order: self.order,
                declared_order_violated,
                rows,
            },
            RowLayout {
                header: self,
                boundaries,
            },
        ))
    }

    fn materialize(
        self,
        graphs: Option<Runs<Option<u64>>>,
        predicates: Option<Runs<u64>>,
        columns: &[Column],
    ) -> Result<Vec<Row>, ContentError> {
        let mut graphs = graphs.map(Runs::values);
        let mut predicates = predicates.map(Runs::values);
        let count = columns[0].values.len();
        let mut rows = Vec::new();
        rows.try_reserve_exact(count)?;
        for (index, primary) in columns[0].values.iter().copied().enumerate() {
            let value = |column: usize| {
                if column == 0 {
                    primary
                } else {
                    columns[column].values[index]
                }
            };
            let graph = graphs
                .as_mut()
                .and_then(|graphs| graphs.next().expect("admitted graph runs"));
            let predicate = predicates.as_mut().and_then(Iterator::next);
            rows.push(self.kind.row(graph, predicate, value));
        }
        Ok(rows)
    }
}

struct Column {
    offset: usize,
    values: Vec<u64>,
}

impl Column {
    fn read(fields: &mut Fields<'_>, positive: bool) -> Result<Self, ContentError> {
        let offset = fields.offset();
        let count = fields.array()?;
        let mut value = 0_u64;
        let mut values = Vec::new();
        for _ in 0..count {
            value = delta_value(fields, value, positive)?;
            push(&mut values, value)?;
        }
        Ok(Self { offset, values })
    }
}

fn delta_value(
    fields: &mut Fields<'_>,
    previous: u64,
    positive: bool,
) -> Result<u64, ContentError> {
    let offset = fields.offset();
    let next = i128::from(previous) + fields.int()?;
    let error = WireError::new(MalformedReason::OutOfRange, offset);
    let value = u64::try_from(next).map_err(|_| error)?;
    if positive && value == 0 {
        return Err(error.into());
    }
    Ok(value)
}

struct DeltaCursor<'a> {
    fields: Fields<'a>,
    current: u64,
    positive: bool,
}

impl DeltaCursor<'_> {
    fn next(&mut self) -> Result<u64, ContentError> {
        self.current = delta_value(&mut self.fields, self.current, self.positive)?;
        Ok(self.current)
    }
}

struct Runs<T> {
    offset: usize,
    entries: Vec<(T, NonZeroU64)>,
    total: u128,
}

impl<T: Copy + PartialEq> Runs<T> {
    fn read(
        fields: &mut Fields<'_>,
        mut value: impl FnMut(&mut Fields<'_>) -> Result<T, ContentError>,
    ) -> Result<Self, ContentError> {
        let offset = fields.offset();
        let count = fields.array()?;
        let mut runs = Vec::new();
        let mut total = 0;
        for _ in 0..count {
            fields.record(2)?;
            let start = fields.offset();
            let current = value(fields)?;
            if runs
                .last()
                .is_some_and(|(previous, _)| *previous == current)
            {
                return Err(WireError::new(MalformedReason::NotDeterministic, start).into());
            }
            let count = fields.positive(MalformedReason::OutOfRange)?;
            total += u128::from(count.get());
            push(&mut runs, (current, count))?;
        }
        Ok(Self {
            offset,
            entries: runs,
            total,
        })
    }

    fn check(&self, count: u64) -> Result<(), ContentError> {
        check_count(self.total, count, self.offset)
    }

    fn values(self) -> impl Iterator<Item = T> {
        self.entries.into_iter().flat_map(|(value, count)| {
            // The total run count agrees with an addressable delta column.
            core::iter::repeat_n(
                value,
                usize::try_from(count.get()).expect("count fits its column"),
            )
        })
    }
}

struct RunCursor<'a, T> {
    fields: Fields<'a>,
    current: Option<T>,
    remaining: u64,
}

impl<'a, T: Copy> RunCursor<'a, T> {
    const fn new(fields: Fields<'a>) -> Self {
        Self {
            fields,
            current: None,
            remaining: 0,
        }
    }

    fn next(
        &mut self,
        read: impl FnOnce(&mut Fields<'a>) -> Result<T, ContentError>,
    ) -> Result<T, ContentError> {
        if let Some(value) = self.current
            && self.remaining > 0
        {
            self.remaining -= 1;
            return Ok(value);
        }
        self.fields.record(2)?;
        let value = read(&mut self.fields)?;
        self.remaining = self.fields.positive(MalformedReason::OutOfRange)?.get() - 1;
        self.current = Some(value);
        Ok(value)
    }
}

fn check_count(actual: u128, expected: u64, offset: usize) -> Result<(), ContentError> {
    if actual != u128::from(expected) {
        return Err(WireError::new(MalformedReason::InconsistentCounts, offset).into());
    }
    Ok(())
}

pub(super) fn graph_name(
    fields: &mut Fields<'_>,
    registry: NonZeroU64,
) -> Result<Option<u64>, ContentError> {
    let offset = fields.offset();
    let length = fields.array()?;
    if length == 0 {
        return Err(WireError::new(MalformedReason::WrongLength, offset).into());
    }
    match (read_enum(fields, 2, registry)?, length) {
        (1, 1) => Ok(None),
        (2, 2) => Ok(Some(fields.uint()?)),
        _ => Err(WireError::new(MalformedReason::WrongLength, offset).into()),
    }
}
