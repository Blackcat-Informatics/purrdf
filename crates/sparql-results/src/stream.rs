// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The row-at-a-time SELECT writer.
//!
//! [`SolutionsWriter`] is the document writer of [`crate::serialize`] cut at the row
//! boundary: it writes the head when opened, one solution per [`SolutionsWriter::write_row`]
//! and the tail on [`SolutionsWriter::finish`]. The resident writers call the same
//! per-format head, row and tail functions, so a document written row by row and the
//! resident document of the same rows are the same bytes by construction.
//!
//! Resident memory is the writer's fixed state (the format, a borrowed header and a
//! borrowed provenance) plus whatever the sink stages; the writer holds no row.

use crate::SparqlResultsFormat;
use crate::error::Error;
use crate::model::{ProvenanceNamespace, ResultProvenance};
use crate::{csv, json, tsv, xml};
use purrdf_core::TermValue;
use purrdf_core::sink::TextOut;

/// Whether an XML document's root declares the ITS namespace.
///
/// SPARQL Results XML declares `xmlns:its` on the root element, which is written before
/// the first row, if and only if some row carries a directional literal. A writer that
/// does not hold the result cannot read that off the rows, so the caller states it. The
/// resident writer decides it by scanning the rows and so always agrees with itself.
/// Other formats ignore it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItsDeclaration {
    /// The root omits the declaration; a row with a directional literal is refused with
    /// [`Error::UndeclaredDirection`].
    Omit,
    /// The root carries the declaration, as it does for any result that holds a
    /// directional literal.
    Declare,
}

/// A SELECT document written one solution at a time into a [`TextOut`].
///
/// # Examples
///
/// ```
/// use purrdf_core::TermValue;
/// use purrdf_sparql_results::{
///     ItsDeclaration, ResultProvenance, SolutionsWriter, SparqlResultsFormat,
/// };
///
/// let variables = vec!["s".to_string()];
/// let provenance = ResultProvenance::default();
/// let mut out = String::new();
/// let mut writer = SolutionsWriter::begin(
///     SparqlResultsFormat::Tsv,
///     &variables,
///     &provenance,
///     None,
///     ItsDeclaration::Omit,
///     &mut out,
/// )
/// .expect("TSV header is valid");
/// writer
///     .write_row(&[Some(TermValue::Iri("http://example.org/s".to_string()))])
///     .expect("row is well formed");
/// let provenance_dropped = writer.finish().expect("document closes");
/// assert!(!provenance_dropped);
/// assert_eq!(out, "?s\n<http://example.org/s>\n");
/// ```
#[must_use = "a document is complete only after `finish` returns"]
pub struct SolutionsWriter<'a, W: TextOut + ?Sized> {
    format: SparqlResultsFormat,
    variables: &'a [String],
    provenance: &'a ResultProvenance,
    namespace: Option<&'a ProvenanceNamespace>,
    its: ItsDeclaration,
    wrote_row: bool,
    out: &'a mut W,
}

impl<'a, W: TextOut + ?Sized> SolutionsWriter<'a, W> {
    /// Write the head of a SELECT document in `format` and return the writer for its rows.
    ///
    /// # Errors
    ///
    /// [`Error::TsvHeader`] for a variable name TSV cannot carry and
    /// [`Error::XmlCharacter`] for one XML cannot. Either leaves at most a prefix of the
    /// document in `out`, which the caller discards.
    pub fn begin(
        format: SparqlResultsFormat,
        variables: &'a [String],
        provenance: &'a ResultProvenance,
        namespace: Option<&'a ProvenanceNamespace>,
        its: ItsDeclaration,
        out: &'a mut W,
    ) -> Result<Self, Error> {
        match format {
            SparqlResultsFormat::Json => json::open_solutions(variables, out),
            SparqlResultsFormat::Xml => {
                xml::write_root_open(its == ItsDeclaration::Declare, out);
                xml::write_head(variables, out)?;
                xml::open_results(out);
            }
            SparqlResultsFormat::Csv => csv::write_header(variables, out),
            SparqlResultsFormat::Tsv => {
                for variable in variables {
                    tsv::check_var_header(variable)?;
                }
                tsv::write_header(variables, out);
            }
        }
        Ok(Self {
            format,
            variables,
            provenance,
            namespace,
            its,
            wrote_row: false,
            out,
        })
    }

    /// Write one solution; `row` is dense over the variables, `None` marking an unbound one.
    ///
    /// # Errors
    ///
    /// The error the resident writer reports for the same row: [`Error::MalformedTerm`]
    /// for an over-wide row, a binding with no variable or a triple term whose predicate
    /// is not an IRI, and [`Error::XmlCharacter`] for XML. XML also returns
    /// [`Error::UndeclaredDirection`] for a directional literal under
    /// [`ItsDeclaration::Omit`]. After an error the document is unfinished; abandon the
    /// writer and discard the output.
    pub fn write_row(&mut self, row: &[Option<TermValue>]) -> Result<(), Error> {
        match self.format {
            SparqlResultsFormat::Json => {
                json::write_solution(self.variables, !self.wrote_row, row, self.out)?;
            }
            SparqlResultsFormat::Xml => {
                if self.its == ItsDeclaration::Omit {
                    let direction = row.iter().enumerate().find(|(_, cell)| {
                        cell.as_ref().is_some_and(xml::term_has_directional_literal)
                    });
                    if let Some((column, _)) = direction {
                        return Err(Error::UndeclaredDirection { column });
                    }
                }
                xml::write_solution(self.variables, row, self.out)?;
            }
            SparqlResultsFormat::Csv => csv::write_solution(self.variables.len(), row, self.out)?,
            SparqlResultsFormat::Tsv => tsv::write_solution(self.variables.len(), row, self.out)?,
        }
        self.wrote_row = true;
        Ok(())
    }

    /// Whether the sink has failed, so the caller can stop producing rows. The sink
    /// reports the failure itself when it is finished.
    #[must_use]
    pub fn sink_failed(&self) -> bool {
        self.out.failed()
    }

    /// Write the tail of the document and report whether a requested provenance
    /// extension was dropped, with the meaning of [`crate::SerializeOutcome::provenance_dropped`].
    ///
    /// # Errors
    ///
    /// [`Error::XmlCharacter`] for a provenance string XML cannot carry.
    pub fn finish(self) -> Result<bool, Error> {
        const QUERY_FORM: &str = "select";
        match self.format {
            SparqlResultsFormat::Json => {
                json::close_solutions(self.out);
                json::finish_srj(QUERY_FORM, self.provenance, self.namespace, self.out);
            }
            SparqlResultsFormat::Xml => {
                xml::close_results(self.out);
                xml::finish_srx(QUERY_FORM, self.provenance, self.namespace, self.out)?;
            }
            SparqlResultsFormat::Csv | SparqlResultsFormat::Tsv => {}
        }
        Ok(crate::provenance_dropped(
            self.format,
            self.provenance,
            self.namespace,
        ))
    }
}

purrdf_hash::debug_non_exhaustive!(['a, W: TextOut + ?Sized] SolutionsWriter<'a, W> { format });
