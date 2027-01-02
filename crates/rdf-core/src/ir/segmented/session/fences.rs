// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The fence section of an open image, and the term lookup that it routes.

use core::cmp::Ordering;

use super::{
    Arc, CachedBlock, GlobalTermId, Reader, SegmentedError, SegmentedReservation, SegmentedSession,
    Shared, Stream, fixed_records, format, lock_read_state,
};
use crate::ir::segmented::query::QueryStorage;
use crate::ir::segmented::term_index::{self, KeyDigest};

/// Upper bound on one provider request of the section, in bytes. A block is
/// never split, so a larger block is requested alone.
const REQUEST_BYTES: usize = 1 << 20;

/// The authenticated blocks of the fence section. Records are read in place:
/// one per index page and one per dictionary page, never one per term.
#[derive(Debug)]
pub(in crate::ir::segmented) struct PageFences {
    blocks: Vec<u8>,
    block_bytes: usize,
    index: Stream,
    dictionary: Stream,
    // The admitted buffer above dies before its original live-byte grant.
    _storage: QueryStorage,
    _owner: SegmentedReservation,
}

impl PageFences {
    /// Read and authenticate the complete section. `None` without one.
    pub(super) fn load(session: &SegmentedSession) -> Result<Option<Shared<Self>>, SegmentedError> {
        let header = &session.header;
        let (Some(section), Some([index, dictionary])) = (header.fences, header.fence_sections()?)
        else {
            return Ok(None);
        };
        let block_bytes =
            usize::try_from(header.block_bytes).map_err(|_| SegmentedError::AddressExhausted)?;
        let count =
            usize::try_from(section.blocks).map_err(|_| SegmentedError::AddressExhausted)?;
        let bytes = count
            .checked_mul(block_bytes)
            .ok_or(SegmentedError::AddressExhausted)?;
        let owner = session.reserve_workspace(
            u64::try_from(Shared::<Self>::allocation_layout().size())
                .map_err(|_| SegmentedError::AddressExhausted)?,
        )?;
        let mut storage = session.workspace()?;
        let mut scratch = session.workspace()?;
        let mut blocks = storage.run(|memory| memory.collect(core::iter::repeat_n(0_u8, bytes)))?;
        let mut digests =
            scratch.run(|memory| memory.collect(core::iter::repeat_n([0_u8; 32], count)))?;
        if count != 0 {
            let mut state = lock_read_state(&session.state);
            if let Some(error) = state.error.clone() {
                return Err(error);
            }
            let mut position = section
                .first
                .checked_mul(u64::from(header.block_bytes))
                .ok_or(SegmentedError::AddressExhausted)?;
            let request = (REQUEST_BYTES / block_bytes).max(1) * block_bytes;
            for output in blocks.chunks_mut(request) {
                session.request(&mut state, position, output)?;
                position = u64::try_from(output.len())
                    .ok()
                    .and_then(|width| position.checked_add(width))
                    .ok_or(SegmentedError::AddressExhausted)?;
            }
            for ((slot, block), digest) in (section.first..)
                .zip(blocks.chunks_exact(block_bytes))
                .zip(&mut digests)
            {
                *digest = format::leaf_digest(slot, block);
            }
            session.authenticate(&mut state, section.first, &mut digests)?;
            drop(state);
        }
        let fences = Self {
            blocks,
            block_bytes,
            index,
            dictionary,
            _storage: storage,
            _owner: owner,
        };
        fences.check_packing(index, format::INDEX_FENCES)?;
        fences.check_packing(dictionary, format::DICTIONARY_FENCES)?;
        drop(digests);
        Shared::try_new(fences)
            .map(Some)
            .map_err(|_| SegmentedError::AllocationFailed("page fences"))
    }

    fn block(&self, slot: u64) -> Option<&[u8]> {
        let start = usize::try_from(slot - self.index.first)
            .ok()?
            .checked_mul(self.block_bytes)?;
        self.blocks.get(start..)?.get(..self.block_bytes)
    }

    /// Records are addressed by ordinal, so every block but the last is full.
    fn check_packing(&self, part: Stream, kind: u8) -> Result<(), SegmentedError> {
        let capacity = (self.block_bytes - 9) / format::FENCE_BYTES;
        let mut remaining = part.rows;
        for slot in part.first..part.first + part.blocks {
            let block = self
                .block(slot)
                .ok_or(SegmentedError::Corrupt("missing fence block"))?;
            let rows = remaining.min(capacity as u64);
            if (fixed_records(block, kind, format::FENCE_BYTES)?.len() / format::FENCE_BYTES) as u64
                != rows
            {
                return Err(SegmentedError::Corrupt("fence block packing is false"));
            }
            remaining -= rows;
        }
        Ok(())
    }

    fn record(&self, part: Stream, ordinal: u64) -> Result<&[u8], SegmentedError> {
        let capacity = ((self.block_bytes - 9) / format::FENCE_BYTES) as u64;
        // The remainder is below a block width, so it fits every host's usize.
        let offset = 9 + (ordinal % capacity) as usize * format::FENCE_BYTES;
        self.block(part.first + ordinal / capacity)
            .and_then(|block| block.get(offset..offset + format::FENCE_BYTES))
            .ok_or(SegmentedError::Corrupt("missing page fence"))
    }

    /// The greatest digest in the table up to the end of an index page.
    fn index(&self, page: u64) -> Result<u64, SegmentedError> {
        Reader::at(self.record(self.index, page)?, 0).u64()
    }

    fn dictionary(&self, page: u64) -> Result<GlobalTermId, SegmentedError> {
        Reader::at(self.record(self.dictionary, page)?, 0).id()
    }
}

impl SegmentedSession {
    /// The one dictionary page whose fence covers `id`, and the page's first identifier.
    pub(super) fn fenced_term_page(
        &self,
        fences: &PageFences,
        id: GlobalTermId,
    ) -> Result<(Arc<CachedBlock>, u64), SegmentedError> {
        let result = (|| {
            let page = format::partition_point(self.header.dictionary.blocks, |page| {
                Ok::<_, SegmentedError>(fences.dictionary(page)? <= id)
            })?
            .checked_sub(1)
            .ok_or(SegmentedError::Corrupt(
                "dictionary fences omit an identifier",
            ))?;
            let fence = fences.dictionary(page)?.index();
            let block = self.block(self.header.dictionary.first + page)?;
            match block.dictionary_range {
                Some((first, end)) if first == fence && (first..end).contains(&id.index()) => {
                    Ok((block, first))
                }
                _ => Err(SegmentedError::Corrupt(
                    "dictionary fence disagrees with its page",
                )),
            }
        })();
        result.or_else(|error| self.fail(error))
    }

    /// Find a wire key with one page of the term index, then confirm the complete
    /// key on the dictionary page that the matching slot names.
    pub(super) fn lookup_fenced_key(
        &self,
        fences: &PageFences,
        key: &[u8],
    ) -> Result<Option<GlobalTermId>, SegmentedError> {
        let digest = KeyDigest::of([key]);
        let result = (|| {
            let pages = self.header.reverse.blocks;
            let first = format::partition_point(pages, |page| {
                Ok::<_, SegmentedError>(fences.index(page)? < digest)
            })?;
            for page in first..pages {
                let fence = fences.index(page)?;
                if let Some(id) = self.probe_index_page(fences, page, fence, digest, key)? {
                    return Ok(Some(id));
                }
                // Only a run of equal digests can continue on the next page.
                if fence != digest {
                    break;
                }
            }
            Ok(None)
        })();
        result.or_else(|error| self.fail(error))
    }

    fn probe_index_page(
        &self,
        fences: &PageFences,
        page: u64,
        fence: u64,
        digest: u64,
        key: &[u8],
    ) -> Result<Option<GlobalTermId>, SegmentedError> {
        let block = self.block(self.header.reverse.first + page)?;
        let slots = fixed_records(&block.encoded, format::TERM_INDEX, term_index::SLOT_BYTES)?
            .as_chunks::<{ term_index::SLOT_BYTES }>()
            .0;
        if slots.len() as u64 != term_index::slots_per_page(self.header.block_bytes) {
            return Err(SegmentedError::Corrupt("term index page packing is false"));
        }
        // The whole page is checked before it can prove an absence: its digests
        // ascend from the fence before it to its own.
        let mut greatest = match page.checked_sub(1) {
            Some(before) => fences.index(before)?,
            None => 0,
        };
        for slot in slots {
            if let Some((stored, _)) = term_index::decode(slot)? {
                if stored < greatest {
                    return Err(SegmentedError::Corrupt("term index slot is misplaced"));
                }
                greatest = stored;
            }
        }
        if greatest != fence {
            return Err(SegmentedError::Corrupt(
                "term index fence disagrees with its page",
            ));
        }
        for slot in slots {
            if let Some((stored, id)) = term_index::decode(slot)?
                && stored == digest
            {
                if self.compare_key(id, key)? == Ordering::Equal {
                    return Ok(Some(id));
                }
                // Two keys may share a digest. A slot that names any other term
                // is false.
                if self.stored_key_digest(id)? != digest {
                    return Err(SegmentedError::Corrupt(
                        "term index slot disagrees with the dictionary",
                    ));
                }
            }
        }
        Ok(None)
    }

    fn stored_key_digest(&self, id: GlobalTermId) -> Result<u64, SegmentedError> {
        let (block, index) = self.term_page(id)?;
        if let Some(records) = block.records() {
            return Ok(KeyDigest::of([records.key(index)]));
        }
        let mut digest = KeyDigest::new();
        self.visit_overflow_key(&block, |chunk, _| {
            digest.update(chunk);
            core::ops::ControlFlow::Continue(())
        })?;
        Ok(digest.finish())
    }
}
