// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Concrete query owners; all vector/string growth stays in the evaluator home.

use purrdf_sparql_eval::{EvalError, WorkspaceAllocation, WorkspaceCapability};

use crate::TextError;

/// The workspace capability's allocation-free stop classes, preserved by TEXT.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CapacityFailure {
    /// The shared account latched its first operational refusal.
    Stopped,
    /// An actual allocation layout cannot be represented.
    LayoutOverflow,
    /// The allocator refused a previously admitted native owner.
    Allocator {
        /// The native allocation that could not be constructed.
        construct: &'static str,
    },
    /// A diagnostic's two borrowed rendering passes differed.
    UnstableDiagnostic,
}

impl CapacityFailure {
    /// `charge`, `resize`, and native reserve helpers return only these classes.
    /// Adding another workspace failure requires extending this explicit mapping.
    pub(crate) fn from_workspace(error: &EvalError) -> Self {
        match error {
            EvalError::WorkspaceStopped => Self::Stopped,
            EvalError::WorkspaceBoundOverflow => Self::LayoutOverflow,
            EvalError::AllocationFailed { construct } => Self::Allocator { construct },
            EvalError::UnstableNativeDiagnostic => Self::UnstableDiagnostic,
            _ => unreachable!("native workspace helpers changed their failure contract"),
        }
    }

    pub(crate) fn into_eval(self) -> EvalError {
        match self {
            Self::Stopped => EvalError::WorkspaceStopped,
            Self::LayoutOverflow => EvalError::WorkspaceBoundOverflow,
            Self::Allocator { construct } => EvalError::AllocationFailed { construct },
            Self::UnstableDiagnostic => EvalError::UnstableNativeDiagnostic,
        }
    }
}

impl core::fmt::Display for CapacityFailure {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        core::fmt::Display::fmt(&self.into_eval(), f)
    }
}

impl std::error::Error for CapacityFailure {}

impl purrdf_hash::error::StructuredError for CapacityFailure {
    purrdf_hash::error_visit! {
        Stopped => "text-capacity-stopped" {},
        LayoutOverflow => "text-capacity-layout-overflow" {},
        Allocator { construct } => "text-capacity-allocator" {
            "construct" => Text(construct),
        },
        UnstableDiagnostic => "text-capacity-unstable-diagnostic" {},
    }
}

pub(crate) fn admitted<T>(value: Result<T, EvalError>) -> Result<T, TextError> {
    value.map_err(|error| TextError::Capacity(CapacityFailure::from_workspace(&error)))
}

pub(crate) fn overflow() -> TextError {
    TextError::Capacity(CapacityFailure::LayoutOverflow)
}

/// One fresh token or generated lexical string, without a lease-dropping clone.
pub(crate) struct QueryString {
    text: String,
    allocation: Option<WorkspaceAllocation>,
}

impl QueryString {
    pub(crate) fn from_parts(text: String, allocation: Option<WorkspaceAllocation>) -> Self {
        Self { text, allocation }
    }
    pub(crate) fn copy(text: &str, workspace: &WorkspaceCapability) -> Result<Self, TextError> {
        let mut result = Self {
            text: String::new(),
            allocation: None,
        };
        admitted(workspace.reserve_string(&mut result.text, &mut result.allocation, text.len()))?;
        result.text.push_str(text);
        Ok(result)
    }

    pub(crate) fn chars(
        chars: impl Iterator<Item = char> + Clone,
        workspace: &WorkspaceCapability,
    ) -> Result<Self, TextError> {
        let bytes = chars
            .clone()
            .try_fold(0usize, |bytes, c| bytes.checked_add(c.len_utf8()))
            .ok_or_else(overflow)?;
        let mut result = Self {
            text: String::new(),
            allocation: None,
        };
        admitted(workspace.reserve_string(&mut result.text, &mut result.allocation, bytes))?;
        result.text.extend(chars);
        Ok(result)
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.text
    }
}

impl core::ops::Deref for QueryString {
    type Target = str;
    fn deref(&self) -> &str {
        &self.text
    }
}

impl core::fmt::Debug for QueryString {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        core::fmt::Debug::fmt(&self.text, f)
    }
}

/// Retain a typed refusal under the query owner, classified as `kind`.
///
/// An unbounded construction-time Data refusal is [`TextError::Data`]; every
/// other refusal is a [`TextError::RetainedDiagnostic`]. Admission refusal is
/// returned as the workspace's own capacity failure.
pub(crate) fn query_error(
    workspace: &WorkspaceCapability,
    kind: purrdf_sparql_eval::NativeDiagnosticKind,
    refusal: crate::data_refusal::DataRefusal,
) -> Result<TextError, TextError> {
    match purrdf_sparql_eval::RetainedNativeFailure::error(kind, refusal, workspace) {
        EvalError::RetainedNativeFailure(failure) => Ok(
            if !workspace.is_bounded() && kind == purrdf_sparql_eval::NativeDiagnosticKind::Data {
                TextError::Data(failure)
            } else {
                TextError::RetainedDiagnostic(failure)
            },
        ),
        error => Err(TextError::Capacity(CapacityFailure::from_workspace(&error))),
    }
}

/// Retain a Data refusal under `workspace`, or the resident owner when none.
pub(crate) fn data_error(
    refusal: crate::data_refusal::DataRefusal,
    workspace: Option<&WorkspaceCapability>,
) -> TextError {
    let resident = WorkspaceCapability::resident();
    query_error(
        workspace.unwrap_or(&resident),
        purrdf_sparql_eval::NativeDiagnosticKind::Data,
        refusal,
    )
    .unwrap_or_else(|failure| failure)
}

pub(crate) fn arithmetic_error(
    cause: crate::arithmetic::ArithmeticRefusal,
    workspace: Option<&WorkspaceCapability>,
) -> TextError {
    let domain = cause.is_domain();
    let diagnostic = matches!(
        cause,
        crate::arithmetic::ArithmeticRefusal::PartitionRank { .. }
    ) || workspace.is_some();
    let resident = WorkspaceCapability::resident();
    match purrdf_sparql_eval::RetainedNativeFailure::error(
        purrdf_sparql_eval::NativeDiagnosticKind::Function,
        cause,
        workspace.unwrap_or(&resident),
    ) {
        EvalError::RetainedNativeFailure(failure) => {
            if diagnostic {
                TextError::RetainedDiagnostic(failure)
            } else if domain {
                TextError::Domain(failure)
            } else {
                TextError::Overflow(failure)
            }
        }
        error => TextError::Capacity(CapacityFailure::from_workspace(&error)),
    }
}

/// Capture the source's original value under the construction API's resident owner.
pub(crate) fn source_error(cause: impl purrdf_hash::error::NativeError + 'static) -> TextError {
    source_error_with(cause, &WorkspaceCapability::resident())
}

pub(crate) fn source_error_with(
    cause: impl purrdf_hash::error::NativeError + 'static,
    workspace: &WorkspaceCapability,
) -> TextError {
    match purrdf_sparql_eval::RetainedNativeFailure::error(
        purrdf_sparql_eval::NativeDiagnosticKind::SourceRead,
        cause,
        workspace,
    ) {
        EvalError::RetainedNativeFailure(failure) => TextError::SourceRead(failure),
        error => TextError::Capacity(CapacityFailure::from_workspace(&error)),
    }
}
