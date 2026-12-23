// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use super::authority::{AuthorityFrame, Digest};
use super::statement::Statement;
use crate::v2::fields::push;
use crate::v2::{ReadFailure, SignatureInputs};

/// A caller grant to choose releases of one public history.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CheckpointGrant {
    /// P6 issuer the caller authorizes.
    pub signer: Digest,
    /// Opaque caller-assigned history identifier.
    pub history: Digest,
}

/// The strongest conclusion from the caller's external release and available authorized evidence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Freshness {
    /// Eligible registry 3 evidence selects the requested state at the
    /// independently supplied release. This does not establish the latest release.
    Current,
    /// An unambiguous earlier release selected this state.
    Historical,
    /// The current release selects another state, with no established earlier selection of this state.
    DifferentState,
    /// The caller supplied no independent current release.
    NoReleaseSelector,
    /// The caller's checkpoint count ceiling was exceeded before reading a frame.
    CheckpointCapacity,
    /// No authorized checkpoint establishes a selection at the requested release.
    NoAuthorizedCheckpoint,
    /// Two authorized records select different states for the current release.
    ConflictingCheckpoints,
    /// A newer authorized record contradicts the caller's selector.
    SupersededSelector,
}

/// Check currentness of a state in a public history. Unknown, invalid or off-role records
/// supply no selection. Individual frame evidence is available through [`AuthorityFrame::verify`].
///
/// Obtain the current release independently from a rollback-resistant channel.
/// Use each carrier's actual opener. Only valid registry 3 checkpoints can
/// confirm or supersede the selector. If an unsupported carrier could affect
/// the current release, resolve it independently before relying on
/// [`Freshness::Current`].
///
/// # Errors
/// Returns a native resource or cryptographic backend failure.
pub fn check_freshness(
    history: &Digest,
    state: &Digest,
    selected_release: Option<u64>,
    frames: &[AuthorityFrame<'_>],
    max_checkpoints: usize,
    keys: &SignatureInputs<'_>,
    grants: &[CheckpointGrant],
) -> Result<Freshness, ReadFailure> {
    let Some(selected) = selected_release else {
        return Ok(Freshness::NoReleaseSelector);
    };
    if frames.len() > max_checkpoints {
        return Ok(Freshness::CheckpointCapacity);
    }
    let mut choices = Vec::new();
    for frame in frames {
        let Ok(proof) = frame.verify(keys)? else {
            continue;
        };
        let Statement::Checkpoint(checkpoint) = proof.statement else {
            continue;
        };
        if checkpoint.history != *history
            || !grants.contains(&CheckpointGrant {
                signer: proof.signer,
                history: *history,
            })
        {
            continue;
        }
        if checkpoint.release > selected {
            return Ok(Freshness::SupersededSelector);
        }
        push(&mut choices, (checkpoint.release, checkpoint.state))?;
    }
    choices.sort_unstable();
    choices.dedup();
    let boundary = choices.partition_point(|(release, _)| *release < selected);
    let current = match &choices[boundary..] {
        [] => return Ok(Freshness::NoAuthorizedCheckpoint),
        [(_, name)] => name,
        _ => return Ok(Freshness::ConflictingCheckpoints),
    };
    if current == state {
        return Ok(Freshness::Current);
    }
    let historical = choices[..boundary]
        .chunk_by(|a, b| a.0 == b.0)
        .any(|release| matches!(release, [(_, name)] if name == state));
    Ok(if historical {
        Freshness::Historical
    } else {
        Freshness::DifferentState
    })
}
