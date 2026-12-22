// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P7 §3.9c selections over physical definitions in the complete file.

use std::collections::TryReserveError;

use super::Segment;
use super::binding_sources::SourceIndexRead;
use super::statement_query::resolve_handles;
use crate::FastMap;
use crate::v2::fields::push;
use crate::v2::summary::{SourceKey, Typed, admit_typed_range, typed_source_key};
use crate::v2::{
    DictionarySourceProbe, RdfFold, ReadError, ReadFailure, ReadLimits, SourceIndexFamily,
    SourceRestriction, TermId, TermReservation, TypedValue,
};

/// Test a physical definition before conversion to an RDF term.
/// Neither test establishes that a line or binding uses the term.
#[derive(Clone, Copy, Debug)]
pub enum DefinitionQuery<'a> {
    /// Exact term identity, including source spelling and blank scope.
    Term(&'a RdfFold, TermId),
    /// Inclusive bounds on one stored kind. Octet endpoints must be equal.
    /// A lexical alias of a stored value does not supply a typed occurrence.
    Values([TypedValue<'a>; 2]),
}

/// A matching definition in the order it appears in the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DefinitionOccurrence {
    /// Resolved handle in the file's term arena.
    pub term: TermId,
    /// File-relative segment ordinal.
    pub segment: u64,
    /// Ordinary position of the frame or its enclosing seal.
    pub position: u64,
    /// Original ordinal in the terms frame, including preceding aliases.
    pub ordinal: u64,
    /// Whether the terms frame came from an opened seal.
    pub sealed: bool,
}

/// Exact matches and physical evidence for one definition test.
#[derive(Debug)]
#[non_exhaustive]
pub struct DefinitionSelection {
    /// Physical definitions tested after posting exclusions.
    pub examined: usize,
    /// Authenticated intervals applied to this test alone.
    pub restrictions: Vec<SourceRestriction>,
    /// Matching definitions in file order, before testing use.
    pub rows: Vec<DefinitionOccurrence>,
}

// Keep a slot for every physical definition. Aliasing can make a
// lexical form and a typed form resolve to the same term handle.
#[derive(Debug)]
enum Slot {
    Term(TermId),
    Value(usize),
    Unavailable,
}

#[derive(Debug)]
pub(super) struct DefinitionFrame {
    segment: u64,
    position: u64,
    sealed: bool,
    slots: Vec<Slot>,
}

// Resolve the VALUES index once per readable definition. Retain only
// the slots and frames after the file read, dropping the temporary map.
#[derive(Debug, Default)]
pub(super) struct DefinitionCapture {
    pub(super) evidence: DefinitionEvidence,
    values: FastMap<TermId, usize>,
}

impl DefinitionCapture {
    pub(super) fn capture(
        &mut self,
        segment: &Segment<'_>,
        position: u64,
        sealed: bool,
        reservation: &TermReservation<'_>,
        count: usize,
        fold: &RdfFold,
    ) -> Result<(), ReadFailure> {
        let known = self.values.len();
        let added = &fold.values()[known..];
        self.values.try_reserve(added.len())?;
        self.values.extend(
            added
                .iter()
                .enumerate()
                .map(|(at, (term, _))| (*term, known + at)),
        );
        let mut slots = Vec::new();
        slots.try_reserve_exact(count)?;
        let mut id = reservation.start;
        // The dictionary has checked run lengths against the decoded payload.
        for (kind, length) in reservation.runs() {
            for _ in 0..length.get() {
                let local = u64::try_from(id).expect("a resolved definition fits its admitted run");
                slots.push(match segment.dictionary.readable_term(local) {
                    Some(term) if matches!(kind, 6 | 7) => {
                        Slot::Value(*self.values.get(&term).ok_or(ReadFailure::MissingContent)?)
                    }
                    Some(term) => Slot::Term(term),
                    None => Slot::Unavailable,
                });
                id += 1;
            }
        }
        debug_assert_eq!(slots.len(), count);
        push(
            &mut self.evidence.frames,
            DefinitionFrame {
                segment: segment.file_ordinal,
                position,
                sealed,
                slots,
            },
        )?;
        Ok(())
    }
}

#[derive(Debug, Default)]
pub(super) struct DefinitionEvidence {
    frames: Vec<DefinitionFrame>,
}

impl DefinitionEvidence {
    #[expect(clippy::result_large_err, reason = "preserve the native read failure")]
    pub(super) fn select(
        &self,
        fold: &RdfFold,
        sources: &SourceIndexRead<'_>,
        query: DefinitionQuery<'_>,
        payload_limit: u64,
        location_limit: u64,
    ) -> Result<DefinitionSelection, ReadError> {
        let allocation = |cause: TryReserveError| ReadError {
            offset: 0,
            failure: cause.into(),
        };
        let (family, exact) = match query {
            DefinitionQuery::Term(operands, term) => {
                let [resolved] =
                    resolve_handles(operands, fold, [Some(term.index())]).map_err(allocation)?;
                (SourceIndexFamily::Dictionary, resolved)
            }
            DefinitionQuery::Values(range) => {
                // A valid relation may exceed the index budget and need a scan.
                // An invalid relation has no residual comparison to execute.
                if admit_typed_range(range, u128::MAX).is_none() {
                    return Err(ReadError {
                        offset: 0,
                        failure: ReadFailure::InvalidValueRange,
                    });
                }
                (SourceIndexFamily::TypedValue, None)
            }
        };
        let mut rows = Vec::new();
        let mut examined = 0;
        let mut examine = |frame: &DefinitionFrame, at: usize| {
            let (term, value) = match frame.slots[at] {
                Slot::Value(index) => {
                    let (term, value) = &fold.values()[index];
                    (*term, Some(value.as_typed()))
                }
                Slot::Term(term) if family == SourceIndexFamily::Dictionary => (term, None),
                // P3 §2.8 keeps the ordinal of an unreadable definition.
                // Only readable value forms contribute to VALUES.
                Slot::Unavailable | Slot::Term(_) => return Ok(()),
            };
            examined += 1;
            let matches = match query {
                DefinitionQuery::Term(..) => Some(term) == exact,
                DefinitionQuery::Values(range) => value.is_some_and(|v| in_range(v, range)),
            };
            if matches {
                push(
                    &mut rows,
                    DefinitionOccurrence {
                        term,
                        segment: frame.segment,
                        position: frame.position,
                        ordinal: at as u64,
                        sealed: frame.sealed,
                    },
                )?;
            }
            Ok::<_, TryReserveError>(())
        };
        let mut next = 0;
        let restrictions = sources.restrict(
            family,
            payload_limit,
            location_limit,
            |segment, limits| query.key(segment, limits),
            |index, locations| {
                let mut postings = locations.iter().peekable();
                while let Some(frame) = self.frames.get(next) {
                    if frame.segment > index.segment
                        || (frame.segment == index.segment
                            && frame.position.saturating_sub(index.first_frame)
                                >= index.frame_count)
                    {
                        break;
                    }
                    if frame.sealed
                        || frame.segment < index.segment
                        || frame.position < index.first_frame
                    {
                        (0..frame.slots.len()).try_for_each(|at| examine(frame, at))?;
                    } else {
                        while let Some(&[position, ordinal]) =
                            postings.next_if(|&&[p, _]| p <= frame.position)
                        {
                            if position == frame.position {
                                // Verified postings come from this clear frame and payload.
                                let at = usize::try_from(ordinal)
                                    .expect("verified ordinal fits the decoded frame");
                                examine(frame, at)?;
                            }
                        }
                    }
                    next += 1;
                }
                Ok(())
            },
        )?;
        for frame in &self.frames[next..] {
            (0..frame.slots.len())
                .try_for_each(|at| examine(frame, at))
                .map_err(allocation)?;
        }
        Ok(DefinitionSelection {
            examined,
            restrictions,
            rows,
        })
    }
}

impl DefinitionQuery<'_> {
    fn key(self, segment: u64, limits: ReadLimits) -> Result<Option<SourceKey>, TryReserveError> {
        match self {
            Self::Term(operands, term) => DictionarySourceProbe::Definition(term)
                .key(operands, segment, limits)
                .map(|key| key.map(Into::into)),
            Self::Values(range) => Ok(typed_source_key(range, limits)),
        }
    }
}

fn in_range(value: TypedValue<'_>, [first, last]: [TypedValue<'_>; 2]) -> bool {
    if let TypedValue::Octets(_) = value {
        // Range admission established identical octet endpoints.
        return value == first;
    }
    let [value, first, last] = [value, first, last].map(Typed::of);
    value.kind() == first.kind() && value.kind() == last.kind() && first <= value && value <= last
}

impl purrdf_hash::error::StructuredError for DefinitionOccurrence {
    purrdf_hash::error_visit! {
        @record self { term, segment, position, ordinal, sealed } => "gts-definition-occurrence" {
            "term" => Unsigned(self.term.index() as u128),
            "segment" => Unsigned(u128::from(self.segment)),
            "position" => Unsigned(u128::from(self.position)),
            "ordinal" => Unsigned(u128::from(self.ordinal)),
            "sealed" => Boolean(self.sealed),
        }
    }
}

impl purrdf_hash::error::StructuredError for DefinitionSelection {
    fn visit<'a>(&'a self, visitor: &mut dyn purrdf_hash::error::ErrorVisitor<'a>) {
        use purrdf_hash::error::{ErrorValue, visit_list};
        visitor.variant("gts-definition-selection");
        visitor.value(
            Some("examined"),
            ErrorValue::Unsigned(self.examined as u128),
        );
        visit_list(
            visitor,
            Some("restrictions"),
            self.restrictions
                .iter()
                .map(|entry| ErrorValue::Record(entry)),
        );
        visit_list(
            visitor,
            Some("rows"),
            self.rows.iter().map(|row| ErrorValue::Record(row)),
        );
    }
}
