// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use purrdf_core::{ResourceDimension, StopCause, TrippedGovernor};
use purrdf_sparql_eval::PartialAnswers;
use purrdf_sparql_eval::eval::{CursorPrefix, SelectCompletion};

use crate::{Error, Limits, read::text, results_capnp as wire};

/// The completion evidence declared by the original result producer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageCompletion<'page> {
    /// More source data may follow. This page does not certify completeness.
    Continued,
    /// The producer confirmed that the result is complete.
    Complete,
    /// The consumer ended a read without reaching its end.
    ConsumerStopped,
    /// The producer certified an incomplete result under a governor.
    Truncated {
        /// Original typed reason evaluation stopped.
        tripped: TrippedGovernor,
        /// What the original producer established about its answer.
        bound: PageBound<'page>,
    },
}

/// The source's certificate for an incomplete result, not a count of page rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageBound<'page> {
    /// Each certified row is an answer, but some answers may be missing.
    Certain(CursorPrefix),
    /// Every answer is in the certified set, but it may contain non-answers.
    AtMost(CursorPrefix),
    /// The named algebra operator prevented either bound from surviving.
    Withheld(&'page str),
}

impl PageCompletion<'_> {
    pub(crate) const fn withheld(self) -> bool {
        matches!(
            self,
            Self::Truncated {
                bound: PageBound::Withheld(_),
                ..
            }
        )
    }
}

impl From<&SelectCompletion> for PageCompletion<'_> {
    fn from(completion: &SelectCompletion) -> Self {
        match completion {
            SelectCompletion::Complete => Self::Complete,
            SelectCompletion::ConsumerStopped => Self::ConsumerStopped,
            SelectCompletion::Truncated { tripped, answers } => Self::Truncated {
                tripped: *tripped,
                bound: match answers {
                    PartialAnswers::Certain(prefix) => PageBound::Certain(*prefix),
                    PartialAnswers::AtMost(prefix) => PageBound::AtMost(*prefix),
                    PartialAnswers::Unknown(barrier) => PageBound::Withheld(barrier.operator()),
                },
            },
        }
    }
}

fn read_prefix(reader: wire::prefix::Reader<'_>) -> Result<CursorPrefix, Error> {
    Ok(CursorPrefix {
        rows: usize::try_from(reader.get_rows()).map_err(|_| {
            Error::overflow(
                "prefix-rows",
                u128::from(reader.get_rows()),
                usize::MAX as u128,
            )
        })?,
        positional: reader.get_positional(),
    })
}

fn read_trip(reader: wire::trip::Reader<'_>) -> Result<TrippedGovernor, Error> {
    use wire::trip::Which;
    Ok(match reader.which()? {
        Which::Unset(()) => return Err(Error::Missing("governor trip")),
        Which::Budget(quantity) => {
            let quantity = quantity?;
            TrippedGovernor::Budget {
                dimension: dimension_from_wire(quantity.get_dimension()?),
                limit: quantity.get_limit(),
                consumed: quantity.get_amount(),
            }
        }
        Which::Refused(quantity) => {
            let quantity = quantity?;
            TrippedGovernor::Refused {
                dimension: dimension_from_wire(quantity.get_dimension()?),
                limit: quantity.get_limit(),
                estimate: quantity.get_amount(),
            }
        }
        Which::Stopped(cause) => TrippedGovernor::Stopped {
            cause: match cause? {
                wire::Stop::Cancelled => StopCause::Cancelled,
                wire::Stop::Deadline => StopCause::Deadline,
            },
        },
    })
}

const fn dimension_from_wire(value: wire::Dimension) -> ResourceDimension {
    match value {
        wire::Dimension::Fuel => ResourceDimension::Fuel,
        wire::Dimension::AnswerRows => ResourceDimension::AnswerRows,
        wire::Dimension::IntermediateCells => ResourceDimension::IntermediateCells,
        wire::Dimension::ScratchBytes => ResourceDimension::ScratchBytes,
        wire::Dimension::RemoteRequests => ResourceDimension::RemoteRequests,
        wire::Dimension::UdfDepth => ResourceDimension::UdfDepth,
        wire::Dimension::Pages => ResourceDimension::Pages,
        wire::Dimension::Bytes => ResourceDimension::Bytes,
        wire::Dimension::LiveBytes => ResourceDimension::LiveBytes,
    }
}

pub(crate) fn read_completion(
    reader: wire::completion::Reader<'_>,
    limits: Limits,
) -> Result<PageCompletion<'_>, Error> {
    use wire::completion::Which;
    Ok(match reader.which()? {
        Which::Unset(()) => return Err(Error::Missing("result completion")),
        Which::Continued(()) => PageCompletion::Continued,
        Which::Complete(()) => PageCompletion::Complete,
        Which::ConsumerStopped(()) => PageCompletion::ConsumerStopped,
        Which::Truncated(truncation) => {
            let truncation = truncation?;
            let tripped = read_trip(truncation.get_cause()?)?;
            let bound = match truncation.which()? {
                wire::truncation::Which::Unset(()) => {
                    return Err(Error::Missing("partial answer certificate"));
                }
                wire::truncation::Which::Certain(prefix) => {
                    PageBound::Certain(read_prefix(prefix?)?)
                }
                wire::truncation::Which::AtMost(prefix) => PageBound::AtMost(read_prefix(prefix?)?),
                wire::truncation::Which::Withheld(operator) => {
                    let operator = text(operator?, limits)?;
                    if operator.is_empty() {
                        return Err(Error::Missing("withholding operator"));
                    }
                    PageBound::Withheld(operator)
                }
            };
            PageCompletion::Truncated { tripped, bound }
        }
    })
}

fn dimension_to_wire<E>(value: ResourceDimension) -> Result<wire::Dimension, Error<E>> {
    Ok(match value {
        ResourceDimension::Fuel => wire::Dimension::Fuel,
        ResourceDimension::AnswerRows => wire::Dimension::AnswerRows,
        ResourceDimension::IntermediateCells => wire::Dimension::IntermediateCells,
        ResourceDimension::ScratchBytes => wire::Dimension::ScratchBytes,
        ResourceDimension::RemoteRequests => wire::Dimension::RemoteRequests,
        ResourceDimension::UdfDepth => wire::Dimension::UdfDepth,
        ResourceDimension::Pages => wire::Dimension::Pages,
        ResourceDimension::Bytes => wire::Dimension::Bytes,
        ResourceDimension::LiveBytes => wire::Dimension::LiveBytes,
        _ => return Err(Error::UnsupportedCompletion("governor dimension")),
    })
}

fn encoded_stop<E>(cause: StopCause) -> Result<wire::Stop, Error<E>> {
    match cause {
        StopCause::Cancelled => Ok(wire::Stop::Cancelled),
        StopCause::Deadline => Ok(wire::Stop::Deadline),
        #[allow(
            unreachable_patterns,
            reason = "Refuse new native stop causes until the wire assigns them an ordinal."
        )]
        _ => Err(Error::UnsupportedCompletion("stop cause")),
    }
}

pub(crate) fn preflight_completion<E>(
    completion: PageCompletion<'_>,
    limits: Limits,
) -> Result<usize, Error<E>> {
    let PageCompletion::Truncated { tripped, bound } = completion else {
        return Ok(0);
    };
    match tripped {
        TrippedGovernor::Budget { dimension, .. } | TrippedGovernor::Refused { dimension, .. } => {
            dimension_to_wire(dimension)?;
        }
        TrippedGovernor::Stopped { cause } => {
            encoded_stop(cause)?;
        }
        _ => return Err(Error::UnsupportedCompletion("governor trip")),
    }
    let PageBound::Withheld(operator) = bound else {
        return Ok(0);
    };
    if operator.is_empty() {
        return Err(Error::Missing("withholding operator"));
    }
    crate::write::text_size(operator.len())?;
    crate::bounded(crate::Dimension::Bytes, operator.len(), limits.bytes)?;
    Ok(operator.len())
}

fn set_trip<E>(
    mut builder: wire::trip::Builder<'_>,
    tripped: TrippedGovernor,
) -> Result<(), Error<E>> {
    let (mut quantity, dimension, limit, amount) = match tripped {
        TrippedGovernor::Budget {
            dimension,
            limit,
            consumed,
        } => (builder.init_budget(), dimension, limit, consumed),
        TrippedGovernor::Refused {
            dimension,
            limit,
            estimate,
        } => (builder.init_refused(), dimension, limit, estimate),
        TrippedGovernor::Stopped { cause } => {
            builder.set_stopped(encoded_stop(cause)?);
            return Ok(());
        }
        _ => return Err(Error::UnsupportedCompletion("governor trip")),
    };
    quantity.set_dimension(dimension_to_wire(dimension)?);
    quantity.set_limit(limit);
    quantity.set_amount(amount);
    Ok(())
}

pub(crate) fn set_completion<E>(
    mut builder: wire::completion::Builder<'_>,
    completion: PageCompletion<'_>,
) -> Result<(), Error<E>> {
    match completion {
        PageCompletion::Continued => builder.set_continued(()),
        PageCompletion::Complete => builder.set_complete(()),
        PageCompletion::ConsumerStopped => builder.set_consumer_stopped(()),
        PageCompletion::Truncated { tripped, bound } => {
            let mut truncated = builder.init_truncated();
            set_trip(truncated.reborrow().init_cause(), tripped)?;
            let (mut prefix, certificate) = match bound {
                PageBound::Certain(prefix) => (truncated.init_certain(), prefix),
                PageBound::AtMost(prefix) => (truncated.init_at_most(), prefix),
                PageBound::Withheld(operator) => {
                    truncated.set_withheld(operator);
                    return Ok(());
                }
            };
            prefix.set_rows(u64::try_from(certificate.rows).map_err(|_| {
                Error::overflow(
                    "prefix-rows",
                    certificate.rows as u128,
                    u128::from(u64::MAX),
                )
            })?);
            prefix.set_positional(certificate.positional);
        }
    }
    Ok(())
}
