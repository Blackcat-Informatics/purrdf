// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use super::{BLOCK_NAME, CANDIDATE_NAME};
use purrdf_core::TermValue;
use purrdf_sparql_eval::{
    EvalError, NativeDiagnosticKind, RetainedNativeFailure, WorkspaceCapability, WorkspaceTerm,
};
use purrdf_xsd::numeric::NumericReadError;

#[derive(Debug)]
pub(crate) enum MissingColumn {
    Candidate,
    Rank,
}

#[derive(Debug)]
struct ColumnRefusal {
    missing: MissingColumn,
    variables: purrdf_sparql_eval::AdmittedVec<purrdf_lex::allocation::SharedText>,
    stratum: Option<super::Iri>,
}

impl purrdf_hash::error::StructuredError for ColumnRefusal {
    purrdf_hash::error_visit! {
        @record self {missing,variables,stratum}=>"retrieval-missing-column"{
            "missing"=>Code(match self.missing {MissingColumn::Candidate=>CANDIDATE_NAME, MissingColumn::Rank=>crate::compile::RANK_NAME}),
            "variables"=>List(self.variables.iter().map(|name|purrdf_hash::error::ErrorValue::Text(name.as_str()))),
            "stratum"=>Value(self.stratum.as_ref().map_or(purrdf_hash::error::ErrorValue::Absent,|iri|purrdf_hash::error::ErrorValue::Iri(iri.as_str()))),
        }
    }
}

impl std::fmt::Display for ColumnRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(stratum) = &self.stratum {
            write!(f, "stratum {stratum}: ")?;
        }
        match self.missing {
            MissingColumn::Candidate => write!(
                f,
                "the unit's solutions project no ?{CANDIDATE_NAME} column: {:?}",
                self.variables.as_slice()
            ),
            MissingColumn::Rank => {
                f.write_str("a shared-rank unit must project its producer's ?rank column")
            }
        }
    }
}

impl std::error::Error for ColumnRefusal {}

impl MissingColumn {
    pub(crate) fn error(
        self,
        variables: &[impl AsRef<str>],
        stratum: Option<&super::Iri>,
        workspace: &WorkspaceCapability,
    ) -> EvalError {
        let retain = || -> Result<ColumnRefusal, EvalError> {
            Ok(ColumnRefusal {
                missing: self,
                variables: purrdf_sparql_eval::AdmittedVec::try_from_iter_admitted(
                    variables
                        .iter()
                        .map(|name| workspace.authored_text(name.as_ref())),
                    workspace,
                )?,
                stratum: stratum
                    .map(|iri| iri.clone_admitted(workspace))
                    .transpose()?,
            })
        };
        let refusal = match retain() {
            Ok(refusal) => refusal,
            Err(error) => return error,
        };
        if stratum.is_some() {
            return purrdf_sparql_eval::RetainedDiagnostic::from_admitted_cause(
                "native-sparql-query-eval",
                refusal,
                workspace,
            )
            .map_or_else(std::convert::identity, EvalError::RetainedDiagnostic);
        }
        RetainedNativeFailure::error(NativeDiagnosticKind::Data, refusal, workspace)
    }
}

#[derive(Debug)]
pub(super) enum CellProblem {
    UnboundCandidate,
    UnboundBlock,
    BlockType,
    BlockIri(EvalError),
    Candidate(EvalError),
    UnboundRank,
    RankType,
    RankLexical(NumericReadError),
    RankNonPositive,
    RankOverflow,
}

#[derive(Debug)]
struct CellError {
    row: u64,
    value: Option<WorkspaceTerm>,
    problem: CellProblem,
}

impl purrdf_hash::error::StructuredError for CellError {
    fn visit<'e>(&'e self, visitor: &mut dyn purrdf_hash::error::ErrorVisitor<'e>) {
        use purrdf_hash::error::ErrorValue;
        visitor.variant(match &self.problem {
            CellProblem::UnboundCandidate => "retrieval-candidate-unbound",
            CellProblem::UnboundBlock => "retrieval-block-unbound",
            CellProblem::BlockType => "retrieval-block-type",
            CellProblem::BlockIri(_) => "retrieval-block-iri",
            CellProblem::Candidate(_) => "retrieval-candidate-lexical",
            CellProblem::UnboundRank => "retrieval-rank-unbound",
            CellProblem::RankType => "retrieval-rank-type",
            CellProblem::RankLexical(_) => "retrieval-rank-lexical",
            CellProblem::RankNonPositive => "retrieval-rank-nonpositive",
            CellProblem::RankOverflow => "retrieval-rank-overflow",
        });
        visitor.value(Some("row"), ErrorValue::Unsigned(u128::from(self.row)));
        visitor.value(
            Some("value"),
            self.value
                .as_deref()
                .map_or(ErrorValue::Absent, |value| ErrorValue::Record(value)),
        );
        visitor.value(
            Some("cause"),
            match &self.problem {
                CellProblem::BlockIri(error) | CellProblem::Candidate(error) => {
                    ErrorValue::Cause(error)
                }
                CellProblem::RankLexical(error) => ErrorValue::Cause(error),
                _ => ErrorValue::Absent,
            },
        );
    }
}

impl std::error::Error for CellError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match &self.problem {
            CellProblem::BlockIri(error) | CellProblem::Candidate(error) => Some(error),
            CellProblem::RankLexical(error) => Some(error),
            _ => None,
        }
    }
}

impl std::fmt::Display for CellError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let rank = self.row;
        let value = self.value.as_deref();
        match &self.problem {
            CellProblem::UnboundCandidate => write!(
                f,
                "the projected ?{CANDIDATE_NAME} column is unbound in row {rank}"
            ),
            CellProblem::UnboundBlock => write!(
                f,
                "the projected ?{BLOCK_NAME} column is unbound in row {rank}, so that row names no block of the candidate universe; a producer that declares a block column owes a block on every row"
            ),
            CellProblem::BlockType => write!(
                f,
                "the projected ?{BLOCK_NAME} column in row {rank} is {:?}, and a block of the candidate universe is named by an IRI",
                value.expect("a type mismatch retains the original cell")
            ),
            CellProblem::BlockIri(error) => {
                let Some(TermValue::Iri(text)) = value else {
                    return Err(std::fmt::Error);
                };
                write!(
                    f,
                    "the projected ?{BLOCK_NAME} column in row {rank} is <{text}>, which is not a valid IRI and so names no block: {error}"
                )
            }
            CellProblem::Candidate(error) => write!(f, "row {rank} names no term: {error}"),
            _ => write!(
                f,
                "row {rank} must supply a positive integer-family ?rank representable as u64, got {value:?}"
            ),
        }
    }
}

impl CellProblem {
    pub(super) fn error(
        self,
        row: u64,
        value: Option<&TermValue>,
        workspace: &WorkspaceCapability,
    ) -> EvalError {
        let value = match value.map(|term| workspace.clone_term(term)).transpose() {
            Ok(value) => value,
            Err(error) => return error,
        };
        RetainedNativeFailure::error(
            NativeDiagnosticKind::Data,
            CellError {
                row,
                value,
                problem: self,
            },
            workspace,
        )
    }
}

pub(super) fn read_rank(value: Option<&TermValue>) -> Result<u64, CellProblem> {
    let Some(value) = value else {
        return Err(CellProblem::UnboundRank);
    };
    let TermValue::Literal {
        lexical_form,
        datatype,
        ..
    } = value
    else {
        return Err(CellProblem::RankType);
    };
    let datatype = purrdf_xsd::XsdDatatype::from_iri(datatype)
        .filter(|datatype| datatype.is_integer_family())
        .ok_or(CellProblem::RankType)?;
    let number = purrdf_xsd::numeric::read_integer_typed(
        purrdf_lex::terminals::trim_ws(lexical_form),
        datatype,
    )
    .map_err(CellProblem::RankLexical)?;
    if number <= 0 {
        return Err(CellProblem::RankNonPositive);
    }
    u64::try_from(number).map_err(|_| CellProblem::RankOverflow)
}
