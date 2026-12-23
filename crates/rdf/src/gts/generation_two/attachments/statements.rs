// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Visible physical occurrences retain their original coordinates and counts.

use purrdf_gts::v2::{
    Line, RdfFold, StatementMatches, StatementOccurrence, StatementPattern, StatementRestriction,
    TermId,
};

use super::super::{Projection, line_error};
use super::{
    Arc, ErrorValue, ErrorVisitor, Memory, PropertyFunctionRegistry, RdfDiagnostic, Relation,
    Resident, StructuredError, TermValue, visit_list,
};

/// Caller-declared predicates for one exact visible statement pattern.
#[derive(Clone, Copy, Debug)]
pub struct StatementRelations<'a> {
    /// Predicate from a reifier to a zero-based index in [`StatementCoverage::rows`].
    pub occurrence_iri: &'a str,
    /// Predicate from an annotation occurrence index to its original count.
    /// A reifier binding has no count.
    pub count_iri: &'a str,
    /// Exact source terms used by the pattern before RDF normalization.
    pub operands: &'a RdfFold,
    /// Immediate components of one binding and tests on a joined annotation.
    pub pattern: StatementPattern,
    /// Maximum decoded bytes per source posting probe.
    pub payload_limit: u64,
    /// Maximum returned locations per source posting probe.
    pub location_limit: u64,
}

/// Source identity of one visible binding or annotation before RDF set union.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StatementWitness {
    /// File-relative segment ordinal.
    pub segment: u64,
    /// Ordinary frame position within the segment.
    pub position: u64,
    /// Encoded row ordinal within the frame.
    pub ordinal: u64,
    /// Whether this occurrence came from an opened sealed frame.
    pub sealed: bool,
    /// Original annotation multiplicity, absent on a reifier binding.
    pub annotation_count: Option<u64>,
}

impl StructuredError for StatementWitness {
    fn visit<'a>(&'a self, visitor: &mut dyn ErrorVisitor<'a>) {
        visitor.variant("gts-statement-witness");
        visitor.value(Some("segment"), ErrorValue::Unsigned(self.segment.into()));
        visitor.value(Some("position"), ErrorValue::Unsigned(self.position.into()));
        visitor.value(Some("ordinal"), ErrorValue::Unsigned(self.ordinal.into()));
        visitor.value(Some("sealed"), ErrorValue::Boolean(self.sealed));
        if let Some(count) = self.annotation_count {
            visitor.value(Some("annotation_count"), ErrorValue::Unsigned(count.into()));
        }
    }
}

/// Physical work and visible matches before SPARQL filtering or pagination.
#[derive(Debug)]
pub struct StatementCoverage {
    /// Rows examined after authenticated exclusions, including residual checks.
    pub examined: usize,
    /// Authenticated posting probes, including intervals with no matching locations.
    pub restrictions: Vec<StatementRestriction>,
    /// Visible matches in file order. The index is local to this prepared view.
    pub rows: Vec<StatementWitness>,
}

impl StructuredError for StatementCoverage {
    fn visit<'a>(&'a self, visitor: &mut dyn ErrorVisitor<'a>) {
        visitor.variant("gts-statement-coverage");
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

pub(super) fn reifier(row: &StatementOccurrence) -> Option<TermId> {
    match row.line {
        Line::ReifierBinding([term, _], _) | Line::Annotation([term, ..], _, _) => Some(term),
        _ => None,
    }
}

impl StatementRelations<'_> {
    pub(super) fn register(
        self,
        selected: StatementMatches<'_>,
        projection: &Projection,
        registry: &mut PropertyFunctionRegistry<'static>,
        indexed: bool,
        memory: &mut Memory<'_, Resident>,
    ) -> Result<StatementCoverage, RdfDiagnostic> {
        let mut occurrences = Vec::new();
        let mut counts = Vec::new();
        let mut rows = Vec::new();
        memory.reserve(&mut rows, selected.rows().len())?;
        memory.reserve(&mut occurrences, selected.rows().len())?;
        let examined = selected.examined_rows();
        let (selected, restrictions) = selected.into_parts();
        for (index, row) in selected.into_iter().enumerate() {
            let term = reifier(&row).ok_or_else(line_error)?;
            let value = projection.relation_term(term, memory)?;
            let id = index as u64;
            occurrences.push([value, TermValue::integer(id)]);
            let annotation_count = row.annotation_count();
            if let Some(count) = annotation_count {
                memory.push(
                    &mut counts,
                    [TermValue::integer(id), TermValue::integer(count)],
                )?;
            }
            let [position, ordinal] = row.location;
            rows.push(StatementWitness {
                segment: row.segment,
                position,
                ordinal,
                sealed: row.sealed,
                annotation_count,
            });
        }
        for (iri, pairs) in [(self.occurrence_iri, occurrences), (self.count_iri, counts)] {
            registry.register(
                memory.string(iri)?,
                Arc::new(Relation::build(pairs, indexed, memory)?),
            );
        }
        Ok(StatementCoverage {
            examined,
            restrictions,
            rows,
        })
    }
}
