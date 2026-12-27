// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! PF-files §7.5 publication of two complete trees through a pinned host.
//!
//! A replacement owns its parent and both tree handles. A lost reply or
//! unproved reversal keeps them in custody. Recovery observes both names
//! under separate authority and never exchanges or deletes a tree.

use std::io;

/// Host identity of a pinned directory. Keep its handle open to prevent reuse.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirectoryId {
    /// Filesystem identity.
    pub device: u64,
    /// Directory identity within that filesystem.
    pub inode: u64,
}

/// A handle-relative construction step could not be confined.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuardError {
    /// The host cannot restrict lookup to a pinned directory without following links.
    Unsupported {
        /// Whether the host resolves names relative to the pinned handle.
        handle_relative: bool,
        /// Whether the host can prevent symbolic link traversal.
        no_follow: bool,
    },
    /// The directory no longer matches the pin.
    Changed {
        /// Pinned directory identity.
        expected: DirectoryId,
        /// Observed directory identity.
        observed: DirectoryId,
    },
    /// The child is an unexpected symbolic link.
    Link,
}

impl thin_rust_error::StructuredError for DirectoryId {
    thin_rust_error::error_visit! {
        @record self { device, inode } => "gts-directory-id" {
            "device" => Unsigned(u128::from(self.device)), "inode" => Unsigned(u128::from(self.inode)),
        }
    }
}

impl thin_rust_error::StructuredError for GuardError {
    thin_rust_error::error_visit! {
        Unsupported { handle_relative, no_follow } => "gts-guard-unsupported" {
            "handle_relative" => Boolean(*handle_relative), "no_follow" => Boolean(*no_follow)
        },
        Changed { expected, observed } => "gts-guard-changed" {
            "expected" => Record(expected), "observed" => Record(observed)
        },
        Link => "gts-guard-link" {},
    }
}

impl DirectoryId {
    /// Check host lookup guarantees, parent identity and the child type
    /// before a construction step.
    ///
    /// # Errors
    /// Refuse unavailable guarantees, changed parents and link traversal.
    pub fn guard(
        self,
        observed: Self,
        handle_relative: bool,
        no_follow: bool,
        child_is_link: bool,
    ) -> Result<(), GuardError> {
        if !handle_relative || !no_follow {
            Err(GuardError::Unsupported {
                handle_relative,
                no_follow,
            })
        } else if self != observed {
            Err(GuardError::Changed {
                expected: self,
                observed,
            })
        } else if child_is_link {
            Err(GuardError::Link)
        } else {
            Ok(())
        }
    }
}

/// Expected identity and digest of a complete tree under one encoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TreePin {
    /// Root directory held by the host.
    pub root: DirectoryId,
    /// Digest of the canonical encoding of the entire tree.
    pub digest: [u8; 32],
}

/// Immutable replacement authority and expected staging result.
///
/// The names are distinct single components relative to the pinned parent.
/// The destination pin comes from the grant before construction. The
/// staging digest comes from the plan, independently of the constructed tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExchangePlan<'a> {
    /// Pinned parent of both names.
    pub parent: DirectoryId,
    /// Destination component.
    pub destination: &'a str,
    /// Private staging component.
    pub staging: &'a str,
    /// Algorithm identifier including the version of its canonical tree encoding.
    pub algorithm: &'a str,
    /// Original destination identity and authorized digest.
    pub original: TreePin,
    /// Staging identity and planned digest.
    pub planned: TreePin,
}

/// Authorization of an exact destination before private construction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReplacementGrant<'a> {
    /// Pinned parent of the authorized name.
    pub parent: DirectoryId,
    /// Single name that may be replaced.
    pub destination: &'a str,
    /// Digest algorithm and encoding rules used when granting authority.
    pub algorithm: &'a str,
    /// Root identity and digest to retain after a successful publication.
    pub original: TreePin,
}

impl ExchangePlan<'_> {
    fn authorized(self, grant: Option<ReplacementGrant<'_>>) -> bool {
        grant.is_some_and(|g| {
            g.parent == self.parent
                && g.destination == self.destination
                && g.algorithm == self.algorithm
                && g.original == self.original
        })
    }

    fn valid(self) -> bool {
        let component =
            |name: &str| !matches!(name, "" | "." | "..") && !name.contains(['/', '\\', '\0']);
        component(self.destination)
            && component(self.staging)
            && self.destination != self.staging
            && !self.algorithm.is_empty()
            && self.original.root != self.planned.root
            && self.parent != self.original.root
            && self.parent != self.planned.root
    }
}

/// Orientation to prove or to require immediately before an exchange.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Orientation {
    /// Original at destination and planned tree at staging.
    Original,
    /// Planned tree at destination and original at staging.
    Replaced,
}

/// Result of one host atomic exchange attempt.
#[derive(Debug)]
pub enum ExchangeReply {
    /// The names were exchanged and the parent synchronized.
    Completed,
    /// The host can prove that neither name changed.
    Unchanged(io::Error),
    /// The host cannot establish completion or durability.
    Unknown(io::Error),
}

/// Authority for exactly one guarded host exchange. Only the publication
/// protocol can issue a permit, after checking the independent grant.
#[derive(Debug)]
pub struct ExchangePermit<'a>(ExchangePlan<'a>, Orientation);

impl<'a> ExchangePermit<'a> {
    /// Consume this permit and return the required pre-exchange orientation.
    #[must_use]
    pub const fn into_parts(self) -> (ExchangePlan<'a>, Orientation) {
        (self.0, self.1)
    }
}

/// Operations under exclusive custody of the parent and both trees.
///
/// Keep all handles live. Operate relative to the pinned parent without
/// following links. Verify its identity before each operation. Never clean up
/// either name on drop. Retain recovery evidence outside both trees.
pub trait ExchangeHost {
    /// Establish custody and persist the plan before the first mutation.
    ///
    /// # Errors
    /// Refuse an unsupported primitive, digest algorithm or custody guarantee,
    /// changed identity, or unavailable recovery storage.
    fn prepare(&mut self, plan: ExchangePlan<'_>) -> io::Result<()>;

    /// Reopen both names without following links and verify the full trees.
    /// Record each unavailable observation independently.
    fn observe(&mut self, plan: ExchangePlan<'_>) -> Observations;

    /// Under the same custody, verify both names still have exactly the
    /// identities of `before` before the atomic exchange. Return
    /// [`ExchangeReply::Unchanged`] without a mutation on a failed guard.
    /// An unacknowledged operation or a failed durability barrier returns
    /// [`ExchangeReply::Unknown`].
    fn exchange(&mut self, permit: ExchangePermit<'_>) -> ExchangeReply;

    /// Reestablish custody and synchronize the parent before recovery.
    ///
    /// # Errors
    /// Refuse an unverified parent, changed journal or failed barrier.
    fn recover(&mut self, plan: ExchangePlan<'_>) -> io::Result<()>;
}

/// Evidence for one name, retaining the root even when the digest is unavailable.
#[derive(Debug)]
pub struct ObservedTree {
    /// Actual identity reached by the name.
    pub root: DirectoryId,
    /// Complete digest, or the cause of the missing digest.
    pub digest: io::Result<[u8; 32]>,
    /// Identity reached by reopening the name after the digest walk.
    pub recheck: io::Result<DirectoryId>,
}

impl ObservedTree {
    fn matches(&self, pin: TreePin) -> bool {
        self.root == pin.root
            && self.digest.as_ref().is_ok_and(|d| *d == pin.digest)
            && self.recheck.as_ref().is_ok_and(|root| *root == pin.root)
    }

    fn changed(&self, expected: DirectoryId) -> bool {
        self.root != expected || self.recheck.as_ref().is_ok_and(|root| *root != expected)
    }

    const fn complete(&self) -> bool {
        self.digest.is_ok() && self.recheck.is_ok()
    }
}

/// Independent evidence from a complete traversal of each name.
#[derive(Debug)]
pub struct Observations {
    /// Destination digest and identity or the cause of their absence.
    pub destination: io::Result<ObservedTree>,
    /// Staging digest and identity or the cause of their absence.
    pub staging: io::Result<ObservedTree>,
}

impl Observations {
    /// Decide whether the pair permits the first exchange. This decision
    /// never establishes that the exchange occurred.
    #[must_use]
    pub fn admits(&self, plan: ExchangePlan<'_>, grant: Option<ReplacementGrant<'_>>) -> bool {
        plan.valid() && plan.authorized(grant) && self.matches(plan, Orientation::Original)
    }

    /// Check the destination and displaced tree independently after exchange.
    #[must_use]
    pub fn verification(&self, plan: ExchangePlan<'_>) -> Verification {
        if self.matches(plan, Orientation::Replaced) {
            Verification::Published
        } else if self.identity_changed(plan) {
            Verification::IdentityChanged
        } else if self.destination.as_ref().is_ok_and(ObservedTree::complete)
            && self.staging.as_ref().is_ok_and(ObservedTree::complete)
        {
            Verification::Mismatch
        } else {
            Verification::Missing
        }
    }

    fn matches(&self, plan: ExchangePlan<'_>, orientation: Orientation) -> bool {
        let (destination, staging) = match orientation {
            Orientation::Original => (plan.original, plan.planned),
            Orientation::Replaced => (plan.planned, plan.original),
        };
        self.destination
            .as_ref()
            .is_ok_and(|p| p.matches(destination))
            && self.staging.as_ref().is_ok_and(|p| p.matches(staging))
    }

    fn identity_changed(&self, plan: ExchangePlan<'_>) -> bool {
        self.destination
            .as_ref()
            .is_ok_and(|p| p.changed(plan.planned.root))
            || self
                .staging
                .as_ref()
                .is_ok_and(|p| p.changed(plan.original.root))
    }
}

/// Require absence at preflight and again before atomic no-replace.
/// A successful check never authorizes an overwriting rename.
///
/// # Errors
/// Report a competing destination or a missing atomic primitive.
pub fn require_fresh(present: bool, no_replace: bool) -> io::Result<()> {
    if present {
        Err(io::ErrorKind::AlreadyExists.into())
    } else if !no_replace {
        Err(io::ErrorKind::Unsupported.into())
    } else {
        Ok(())
    }
}

/// Evidence at the post-exchange checkpoint, before any reversal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verification {
    /// Both names have the expected complete trees.
    Published,
    /// A changed identity forbids any attempt at reversal.
    IdentityChanged,
    /// The digest check failed. A fresh identity guard must precede reversal.
    Mismatch,
    /// A verification result is absent. Require the same guard.
    Missing,
}

/// Last operation that prevents a conclusive result.
#[derive(Debug)]
pub enum ExchangeFailure {
    /// A durable plan exists without a conclusive exchange acknowledgement.
    Interrupted,
    /// Invalid plan or absent replacement authority.
    Authority,
    /// Host capability, custody or journal refused before exchange.
    Preparation(io::Error),
    /// The original pair did not verify before exchange.
    Before,
    /// The initial exchange failed or its acknowledgement was lost.
    Exchange(io::Error),
    /// The observed names no longer identify the exchanged trees.
    Identity,
    /// The single permitted reversal failed or could not be authorized.
    Reversal(io::Error),
    /// Both original pins could not be proved after reversal.
    Restoration,
}

impl thin_rust_error::StructuredError for ExchangeFailure {
    thin_rust_error::error_visit! {
        Interrupted => "gts-exchange-interrupted" {},
        Authority => "gts-exchange-authority" {},
        Preparation(cause) => "gts-exchange-preparation" { "cause" => Cause(cause) },
        Before => "gts-exchange-before" {},
        Exchange(cause) => "gts-exchange-failed" { "cause" => Cause(cause) },
        Identity => "gts-exchange-identity" {},
        Reversal(cause) => "gts-exchange-reversal" { "cause" => Cause(cause) },
        Restoration => "gts-exchange-restoration" {},
    }
}

/// Exchange evidence in observation order. A missing step was never reached.
#[derive(Debug, Default)]
pub struct ExchangeEvidence {
    /// Last pre-exchange check.
    pub before: Option<Observations>,
    /// Check of both names after a known exchange.
    pub after: Option<Observations>,
    /// Check of both names after a known reversal.
    pub restored: Option<Observations>,
    /// Failure blocking acceptance or the cause of a pre-exchange refusal.
    pub failure: Option<ExchangeFailure>,
    /// Most recent authorized recovery, including barrier failure.
    pub recovery: Option<io::Result<Observations>>,
}

/// Custody of both trees and the evidence needed to settle replacement.
#[derive(Debug)]
pub struct Replacement<'a, H> {
    host: H,
    plan: ExchangePlan<'a>,
    evidence: ExchangeEvidence,
}

/// Disposition of the tree pair. Only the two proved orientations release
/// the host. Neither disposition deletes a tree.
#[derive(Debug)]
#[must_use]
pub enum Publication<'a, H> {
    /// Both new names verified. Keep the displaced tree until explicit commit.
    Published(H, ExchangeEvidence),
    /// No exchange took place.
    Refused(H, ExchangeEvidence),
    /// Refusal after proving both original names and digests.
    Restored(H, ExchangeEvidence),
    /// Retain both trees, handles and observations without further mutation.
    Indeterminate(Replacement<'a, H>),
}

/// Independent authority to recognize one orientation during recovery.
#[derive(Clone, Copy, Debug)]
pub struct RecoveryGrant<'a> {
    /// Exact identities, digests, names and algorithm authorized for recovery.
    pub plan: ExchangePlan<'a>,
    /// The only orientation this recovery may accept.
    pub orientation: Orientation,
}

/// Exchange an authorized destination with a privately constructed staging tree.
/// Supply the original replacement grant independently of the staged plan.
/// An unknown reply never authorizes another exchange.
pub fn publish<'a, H: ExchangeHost>(
    mut host: H,
    plan: ExchangePlan<'a>,
    grant: Option<ReplacementGrant<'_>>,
) -> Publication<'a, H> {
    let mut evidence = ExchangeEvidence::default();
    let refusal = if !plan.valid() || !plan.authorized(grant) {
        ExchangeFailure::Authority
    } else if let Err(error) = host.prepare(plan) {
        ExchangeFailure::Preparation(error)
    } else {
        let before = host.observe(plan);
        let admitted = before.admits(plan, grant);
        evidence.before = Some(before);
        if admitted {
            return Replacement {
                host,
                plan,
                evidence,
            }
            .exchange();
        }
        ExchangeFailure::Before
    };
    evidence.failure = Some(refusal);
    Publication::Refused(host, evidence)
}

impl<'a, H: ExchangeHost> Replacement<'a, H> {
    /// Resume a journaled but unsettled exchange without replaying it.
    /// The host must verify the durable record and custody during recovery.
    /// This operation alone grants no permission to mutate or accept a tree.
    #[must_use]
    pub fn interrupted(host: H, plan: ExchangePlan<'a>) -> Self {
        Self {
            host,
            plan,
            evidence: ExchangeEvidence {
                failure: Some(ExchangeFailure::Interrupted),
                ..ExchangeEvidence::default()
            },
        }
    }

    /// Original pins and both names to include in a recovery request.
    #[must_use]
    pub const fn plan(&self) -> ExchangePlan<'a> {
        self.plan
    }

    /// Every exchange and reversal observation, including unavailable evidence.
    #[must_use]
    pub const fn evidence(&self) -> &ExchangeEvidence {
        &self.evidence
    }

    fn pending(mut self, failure: ExchangeFailure) -> Publication<'a, H> {
        self.evidence.failure = Some(failure);
        Publication::Indeterminate(self)
    }

    fn exchange(mut self) -> Publication<'a, H> {
        match self
            .host
            .exchange(ExchangePermit(self.plan, Orientation::Original))
        {
            ExchangeReply::Completed => {}
            ExchangeReply::Unchanged(error) => {
                self.evidence.failure = Some(ExchangeFailure::Exchange(error));
                return Publication::Refused(self.host, self.evidence);
            }
            ExchangeReply::Unknown(error) => return self.pending(ExchangeFailure::Exchange(error)),
        }
        let after = self.host.observe(self.plan);
        let check = after.verification(self.plan);
        self.evidence.after = Some(after);
        if check == Verification::Published {
            return Publication::Published(self.host, self.evidence);
        }
        if check == Verification::IdentityChanged {
            return self.pending(ExchangeFailure::Identity);
        }
        // The host must recheck both exchanged identities under the pinned
        // parent even when the prior observation omitted one digest.
        match self
            .host
            .exchange(ExchangePermit(self.plan, Orientation::Replaced))
        {
            ExchangeReply::Completed => {}
            ExchangeReply::Unchanged(error) | ExchangeReply::Unknown(error) => {
                return self.pending(ExchangeFailure::Reversal(error));
            }
        }
        let restored = self.host.observe(self.plan);
        let verified = restored.matches(self.plan, Orientation::Original);
        self.evidence.restored = Some(restored);
        if verified {
            Publication::Restored(self.host, self.evidence)
        } else {
            self.pending(ExchangeFailure::Restoration)
        }
    }

    /// Recheck a pending result under independent authority. Recovery never
    /// swaps a name. Accepting the replacement also requires the original
    /// replacement grant. Missing or contradictory evidence retains custody.
    pub fn recover(
        mut self,
        grant: Option<RecoveryGrant<'_>>,
        replacement: Option<ReplacementGrant<'_>>,
    ) -> Publication<'a, H> {
        let Some(grant) = grant.filter(|grant| self.plan.valid() && grant.plan == self.plan) else {
            return Publication::Indeterminate(self);
        };
        if grant.orientation == Orientation::Replaced && !self.plan.authorized(replacement) {
            return Publication::Indeterminate(self);
        }
        let observed = self
            .host
            .recover(self.plan)
            .map(|()| self.host.observe(self.plan));
        let verified = observed
            .as_ref()
            .is_ok_and(|pair| pair.matches(self.plan, grant.orientation));
        self.evidence.recovery = Some(observed);
        if !verified {
            return Publication::Indeterminate(self);
        }
        match grant.orientation {
            Orientation::Original => Publication::Restored(self.host, self.evidence),
            Orientation::Replaced => Publication::Published(self.host, self.evidence),
        }
    }
}
