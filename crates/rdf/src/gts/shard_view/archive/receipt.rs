// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! PurRDF strict RDF extension to the public P10 reconstruction record.

use purrdf_core::{FastMap, SegmentedReceiptAuthority};
use purrdf_gts::v2::snapshot::{
    BootstrapRead, SnapshotBounds, SnapshotReader, SnapshotSelector,
    native::{CertifiedShardSet, NativeShardSet, ShardSetIdentity},
};
use purrdf_hash::blake3;
use purrdf_lex::allocation::{Memory, Resident};

use super::{ShardArchive, ShardQueryError, StrictShardProjection, ranges};

const STRICT: &[u8] = b"RDF12\x01";

impl ShardArchive {
    /// Encode a public set reconstruction and its strict RDF fixed point
    /// under a byte ceiling. Authenticate the exact result independently.
    /// This certifies core scans only. Descriptor proofs remain local.
    ///
    /// # Errors
    /// Returns a capacity or storage refusal before publishing partial bytes.
    pub fn receipt(&self, max_bytes: usize) -> Result<Vec<u8>, ShardQueryError> {
        let prefix = self.proof.trust.receipt_prefix();
        let size = self
            .proof
            .datatypes
            .iter()
            .try_fold(
                prefix.len() + STRICT.len() + 8 + 32 + 1,
                |sum, (name, _)| sum.checked_add(name.len())?.checked_add(1),
            )
            .filter(|&n| n <= max_bytes)
            .ok_or(ShardQueryError::Capacity)?;
        let mut bytes = Vec::new();
        Memory::new(&mut Resident).reserve(&mut bytes, size)?;
        bytes.extend_from_slice(&prefix);
        bytes.extend_from_slice(STRICT);
        bytes.extend_from_slice(&(self.bytes.len() as u64).to_be_bytes());
        bytes.extend_from_slice(blake3::hash(&self.bytes).as_bytes());
        bytes.push(u8::from(self.proof.triples));
        // Strict RDF datatype IRIs cannot contain NUL.
        for (name, _) in &self.proof.datatypes {
            bytes.extend_from_slice(name.as_bytes());
            bytes.push(0);
        }
        Ok(bytes)
    }

    /// Reopen a public set without its sources or resident members. Supply
    /// an independently current selection and an authority that authenticates
    /// the entire output of [Self::receipt], including strict RDF admission.
    /// A signature over the publication alone cannot authorize this step.
    /// The byte ceiling covers the resident set and receipt together.
    /// Transport limits cover bootstrap and datatype rank resolution.
    /// Supply authorized member ranges through [Self::view_with_members].
    ///
    /// # Errors
    /// Returns the authority's native refusal, a mismatched receipt or
    /// selection, a transport failure, or a capacity or storage refusal.
    pub fn reopen(
        bytes: Vec<u8>,
        expected: ShardSetIdentity,
        receipt: &[u8],
        authority: &impl SegmentedReceiptAuthority,
        max_bytes: usize,
        transport: SnapshotBounds,
    ) -> Result<Self, ShardQueryError> {
        if bytes
            .len()
            .checked_add(receipt.len())
            .is_none_or(|n| n > max_bytes)
        {
            return Err(ShardQueryError::Capacity);
        }
        let (size, input) = ranges(&bytes);
        let mut reader = SnapshotReader::new(size, transport, input);
        let catalog = reader.open(BootstrapRead::Exact, Some(expected.publication))?;
        let selector = SnapshotSelector::State(expected.variant, expected.state);
        let selection = reader
            .select(&catalog, Some(selector))?
            .ok_or(ShardQueryError::Selection)?;
        let set = NativeShardSet::open(&selection, expected.history)?;
        if set.identity() != expected {
            return Err(ShardQueryError::Selection);
        }
        let (trust, application) = CertifiedShardSet::reopen(&set, receipt, authority)?;
        let Some((&flag, names)) = application
            .strip_prefix(STRICT)
            .and_then(|b| b.strip_prefix(&size.to_be_bytes()))
            .and_then(|b| b.strip_prefix(blake3::hash(&bytes).as_bytes()))
            .and_then(<[u8]>::split_first)
        else {
            return Err(ShardQueryError::Selection);
        };
        if flag > 1 || (!names.is_empty() && names.last() != Some(&0)) {
            return Err(ShardQueryError::Selection);
        }
        let names = str::from_utf8(names).map_err(|_| ShardQueryError::Selection)?;
        let mut sorted = Vec::new();
        let mut resident = Resident;
        let mut memory = Memory::new(&mut resident);
        for name in names.split_terminator('\0') {
            if sorted.last().is_some_and(|&prior| prior >= name)
                || !matches!(purrdf_iri::is_absolute(name), Ok(true))
            {
                return Err(ShardQueryError::Selection);
            }
            memory.push(&mut sorted, name)?;
        }
        let proof = StrictShardProjection::bind(&set, trust, &mut reader, sorted, flag == 1)?;
        let traffic = reader.traffic();
        drop(reader);
        Ok(Self {
            set,
            selection,
            proof,
            pages: Vec::new(),
            bytes,
            members: FastMap::default(),
            traffic,
        })
    }
}
