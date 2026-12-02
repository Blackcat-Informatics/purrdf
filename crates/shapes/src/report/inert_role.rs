// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::cmp::Ordering;

use purrdf_lex::allocation::StorageError;

use crate::profile::ShaclProfile;
use crate::term::{NamedNode, Term};

/// The executable position where a recognized declaration remains inert.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum InertRolePosition {
    /// A built-in role in the shapes graph, not an ordinary graph read.
    NativeRole,
    /// An explicit target declaration in the data graph.
    DataTarget,
    /// A declaration whose execution depends on where or how it occurs.
    ContextualForm,
    /// An RDF-star override attached to a constraint parameter statement.
    ConstraintParameter {
        /// The parameter predicate of the asserted statement.
        parameter: NamedNode,
    },
}

/// Why an attempted executable position is inactive under the selected law.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum InertRoleReason {
    /// The selected profile does not recognize this executable role.
    NotInProfile,
    /// The profile treats this property as metadata, not executable syntax.
    MetadataOnly,
    /// This profile executes the rule only when attached to a shape.
    RequiresShapeAttachment,
}

/// A recognized executable position ignored by the selected SHACL profile.
/// This is an advisory, not a validation result or a source graph edit.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct InertProfileRole {
    term: NamedNode,
    owner: Term,
    position: InertRolePosition,
    profile: ShaclProfile,
    reason: InertRoleReason,
}

impl InertProfileRole {
    pub(crate) fn try_new(
        term: &str,
        owner: &Term,
        position: InertRolePosition,
        profile: ShaclProfile,
        reason: InertRoleReason,
    ) -> Result<Self, StorageError> {
        Ok(Self {
            term: NamedNode::try_from_iri(term)?,
            owner: owner.try_clone()?,
            position,
            profile,
            reason,
        })
    }

    pub(crate) fn try_clone(&self) -> Result<Self, StorageError> {
        let position = match &self.position {
            InertRolePosition::NativeRole => InertRolePosition::NativeRole,
            InertRolePosition::DataTarget => InertRolePosition::DataTarget,
            InertRolePosition::ContextualForm => InertRolePosition::ContextualForm,
            InertRolePosition::ConstraintParameter { parameter } => {
                InertRolePosition::ConstraintParameter {
                    parameter: NamedNode::try_from_iri(parameter.as_str())?,
                }
            }
        };
        Self::try_new(
            self.term.as_str(),
            &self.owner,
            position,
            self.profile,
            self.reason,
        )
    }

    /// The vocabulary term used in the inactive role.
    #[must_use]
    pub const fn term(&self) -> &NamedNode {
        &self.term
    }

    /// The owning shape or declaration.
    #[must_use]
    pub const fn owner(&self) -> &Term {
        &self.owner
    }

    /// The executable position in which this term occurs.
    #[must_use]
    pub const fn position(&self) -> &InertRolePosition {
        &self.position
    }

    /// The profile under which the role remains inactive.
    #[must_use]
    pub const fn profile(&self) -> ShaclProfile {
        self.profile
    }

    /// The applicable profile distinction.
    #[must_use]
    pub const fn reason(&self) -> InertRoleReason {
        self.reason
    }

    pub(super) fn canonical_cmp(&self, other: &Self) -> Ordering {
        crate::term::canonical_cmp(&self.owner, &other.owner)
            .then_with(|| self.term.cmp(&other.term))
            .then_with(|| self.position.cmp(&other.position))
            .then_with(|| self.profile.id().cmp(other.profile.id()))
            .then_with(|| self.reason.cmp(&other.reason))
    }
}
