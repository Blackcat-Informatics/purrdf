// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P12 §9.2. Only the writer session can retain verification. Restart,
//! freeze, recovery-only, receipts and handoff use independent full reads.

use super::{
    Bank, Digest, Error, Failure, FilePin, Head, Meter, Mode, Protection, Publication, Recovery,
    Release, Request, Resource, SelectedPage, Storage, decision::Decision, directory::Retained,
    protection::Plain, storage::Locked,
};
use purrdf_hash::wipe_secret;

/// Storage evidence under an uninterrupted exclusive writer fence.
/// Only a storage adapter that can detect changes to every byte, including
/// latent corruption, rollback and writes through other handles, can supply
/// this evidence. A timestamp or lock alone is insufficient.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Continuity {
    /// Unique to this protected interval, object and grant, including the
    /// key assignment. Retire on any unreconciled change, interruption,
    /// restart, loss of authority or loss of protection. Never recycle.
    pub fence: Digest,
    /// Exact current version, covering even inactive slots. Within this
    /// fence only the specified writes by this session may advance it.
    pub version: Digest,
}

/// Verification selected for an edit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Method {
    /// Three full recovery walks for an ordinary publication.
    #[default]
    Full,
    /// Full base and durable reread followed by protected publication.
    Establish,
    /// Continue a previously verified protected interval.
    Reuse,
}

/// Verification and storage traffic for the last operation. Logical
/// charges remain available separately through [`Meter::charges`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Traffic {
    /// Whether unchanged page verification was retained.
    pub method: Method,
    /// Bytes requested from storage, including write comparisons.
    pub read: u64,
    /// Message bytes hashed under the P12 meter, excluding reused work.
    pub hashed: u64,
    /// Bytes copied into reconstructed images, edits, retained data,
    /// directory buffers, slot payloads and the local file mirror.
    /// Excludes fixed record fields and storage adapter internals.
    pub copied: u64,
    /// Mutable bytes submitted to storage.
    pub written: u64,
    /// Protected bytes retained after this operation, including both trees.
    pub retained: usize,
}

impl Traffic {
    pub(super) const fn empty() -> Self {
        Self {
            method: Method::Full,
            read: 0,
            hashed: 0,
            copied: 0,
            written: 0,
            retained: 0,
        }
    }
}

/// Storage for one continuously protected writer. Keep it inside the same
/// private boundary as the working image. Drop it before releasing the
/// fence. Never use it as a witness, an authorization or a retry receipt.
pub struct Session {
    limit: usize,
    cache: Option<Box<Cache>>,
    traffic: Traffic,
}
purrdf_hash::debug_non_exhaustive!(Session {});

struct Cache {
    binding: Binding,
    decision: Digest,
    invocation: Digest,
    roots: Roots,
    file: Plain,
    retained: usize,
}

#[derive(PartialEq, Eq)]
struct Binding {
    pin: FilePin,
    proof: Continuity,
    actor: Digest,
    audience: Digest,
    release: Digest,
    definition: super::ValueName,
}

impl Drop for Cache {
    fn drop(&mut self) {
        wipe_secret(&mut self.decision);
        wipe_secret(&mut self.invocation);
        wipe_secret(&mut self.binding.actor);
        wipe_secret(&mut self.binding.audience);
        wipe_secret(&mut self.binding.release);
        wipe_secret(&mut self.binding.definition.digest);
        wipe_secret(&mut self.binding.proof.fence);
        wipe_secret(&mut self.binding.proof.version);
        wipe_secret(&mut self.binding.pin.identity);
    }
}

pub(super) struct Roots {
    image: Retained,
    directory: Retained,
    generations: Vec<u64>,
    publishing: Option<u64>,
}

impl Drop for Roots {
    fn drop(&mut self) {
        wipe_secret(&mut self.generations);
        wipe_secret(std::slice::from_mut(&mut self.publishing));
    }
}

impl Roots {
    fn required(file: usize, size: usize, count: usize) -> Result<usize, Error> {
        let directory = count.div_ceil(8) + count * 32;
        [
            size_of::<Cache>(),
            file,
            count * size_of::<u64>(),
            Retained::storage(size)?,
            Retained::storage(directory)?,
        ]
        .into_iter()
        .try_fold(0usize, |total, n| {
            total.checked_add(n).ok_or(Error::Overflow)
        })
    }

    fn build(base: &Recovery, meter: &mut Meter) -> Result<Self, Error> {
        let bytes = base.image.as_bytes();
        let count = base.pages.len();
        let copied = (bytes.len() + count * size_of::<u64>()) as u64;
        meter.debit(Resource::Work, copied)?;
        let mut generations = Vec::new();
        generations.try_reserve_exact(count)?;
        let copy = Plain(super::copy(bytes)?);
        meter.copied(bytes.len() as u64);
        let image = Retained::build(copy, &base.decision.image, meter)?;
        let data = base.directory_bytes(meter)?;
        meter.copied(data.0.len() as u64);
        let directory = Retained::build(data, &base.decision.directory, meter)?;
        generations.extend(base.pages.iter().map(|page| page.generation));
        meter.copied((count * size_of::<u64>()) as u64);
        Ok(Self {
            image,
            directory,
            generations,
            publishing: None,
        })
    }

    pub(super) fn prepare(
        &mut self,
        generation: u64,
        bytes: &[u8],
        selection: &[u8],
        ids: &[Digest],
        meter: &mut Meter,
    ) -> Result<(Digest, Digest), Error> {
        let length = selection.len() + size_of_val(ids);
        meter.debit(Resource::Work, length as u64)?;
        let mut data = Plain(Vec::new());
        data.0.try_reserve_exact(length)?;
        data.0.extend_from_slice(selection);
        data.0.extend_from_slice(ids.as_flattened());
        meter.copied(length as u64);
        if self.directory.bytes().len() != length || self.generations.len() != ids.len() {
            return Err(Error::Mismatch);
        }
        for (index, previous) in self.generations.iter_mut().enumerate() {
            let mask = 1 << (index % 8);
            if (selection[index / 8] ^ self.directory.bytes()[index / 8]) & mask != 0 {
                *previous = generation;
            }
        }
        self.publishing = Some(generation);
        let image = self.image.update(bytes, meter, &mut |_, _| {})?;
        let directory = self.directory.update(&data.0, meter, &mut |_, _| {})?;
        Ok((image, directory))
    }

    pub(super) fn confirm(
        &self,
        input: &[u8],
        locked: &mut Locked<'_, '_>,
        extents: &super::slot::Extents,
        meter: &mut Meter,
    ) -> Result<(), Error> {
        let count = self.generations.len();
        for bank in [Bank::Zero, Bank::One] {
            let slot = extents.get(bank, count)?;
            locked.confirm(slot.start, &input[slot.start..slot.end], meter)?;
        }
        if let Some(generation) = self.publishing {
            for (i, &last) in self.generations.iter().enumerate() {
                if last == generation {
                    let slot = extents.get(self.bank(i), i)?;
                    locked.confirm(slot.start, &input[slot.start..slot.end], meter)?;
                }
            }
        }
        Ok(())
    }

    fn bank(&self, i: usize) -> Bank {
        if self.directory.bytes()[i / 8] & (1 << (i % 8)) == 0 {
            Bank::Zero
        } else {
            Bank::One
        }
    }

    pub(super) fn page(
        &self,
        coordinate: usize,
        bank: Bank,
        start: usize,
        length: usize,
    ) -> Result<Option<(SelectedPage, &[u8])>, Error> {
        let generation = *self.generations.get(coordinate).ok_or(Error::Invalid)?;
        if self.publishing == Some(generation) {
            return Ok(None);
        }
        let directory = self.directory.bytes();
        if self.bank(coordinate) != bank {
            return Err(Error::Invalid);
        }
        let offset = self.generations.len().div_ceil(8) + coordinate * 32;
        let identifier = *directory[offset..].first_chunk().ok_or(Error::Invalid)?;
        let bytes = self
            .image
            .bytes()
            .get(start..start + length)
            .ok_or(Error::Mismatch)?;
        Ok(Some((
            SelectedPage {
                bank,
                generation,
                identifier,
            },
            bytes,
        )))
    }

    pub(super) fn verify(
        &self,
        decision: &Decision,
        image: &[u8],
        ids: &[Digest],
        meter: &mut Meter,
    ) -> Result<(), Error> {
        let directory = self.directory.bytes();
        meter.debit(Resource::Work, (directory.len() + image.len()) as u64)?;
        meter.reused(|cost| {
            cost.hash(directory.len() as u64)?;
            cost.hash(image.len() as u64)
        })?;
        if decision.directory != self.directory.root()
            || decision.image != self.image.root()
            || directory.strip_prefix(decision.selection.0.as_slice()) != Some(ids.as_flattened())
            || self.image.bytes() != image
        {
            return Err(Error::Invalid);
        }
        Ok(())
    }
}

impl Session {
    /// Bound the protected file mirror, image, directory, generations and
    /// tree storage together. If the budget cannot hold them use full reads.
    #[must_use]
    pub const fn new(maximum_retained: usize) -> Self {
        Self {
            limit: maximum_retained,
            cache: None,
            traffic: Traffic::empty(),
        }
    }

    /// Physical work and retained storage for the last attempt, including failure.
    #[must_use]
    pub const fn traffic(&self) -> Traffic {
        self.traffic
    }

    /// Discard the protected selection and wipe all retained content.
    pub fn discard(&mut self) {
        self.cache = None;
        self.traffic.retained = 0;
    }

    /// Submit under a continuous fence or perform independent recovery.
    /// Recheck grants and key custody on each operation. Preserve the
    /// original request and keep the file fenced on an uncertain outcome.
    ///
    /// # Errors
    /// Propagate the same refusals and uncertainty as [`Release::transact`].
    /// Loss of storage protection after a write is indeterminate.
    pub fn transact(
        &mut self,
        release: &Release<'_>,
        storage: &mut dyn Storage,
        request: &Request<'_>,
        mode: Mode,
        mut protection: Protection<'_, '_>,
        meter: &mut Meter,
    ) -> Result<Publication, Failure> {
        let start = meter.traffic();
        self.traffic = Traffic::default();
        let mut attempt = Self::new(self.limit);
        attempt.cache = self.cache.take();
        let mut result =
            release.execute(storage, request, mode, &mut protection, meter, &mut attempt);
        self.traffic = attempt.traffic;
        if meter.guest_charges().is_none()
            && matches!(result, Err(Failure::Refused(Error::ContinuityLost)))
        {
            attempt.discard();
            self.traffic.method = Method::Full;
            result = release.execute(
                storage,
                request,
                mode,
                &mut protection,
                meter,
                &mut Self::new(0),
            );
        }
        if result
            .as_ref()
            .is_ok_and(|publication| !publication.recovered)
        {
            self.cache = attempt.cache;
        } else {
            self.discard();
        }
        let end = meter.traffic();
        self.traffic.read = end.read - start.read;
        self.traffic.hashed = end.hashed - start.hashed;
        self.traffic.copied = end.copied - start.copied;
        self.traffic.written = end.written - start.written;
        result
    }

    pub(super) fn begin_resolution(&mut self) {
        self.discard();
        self.traffic.method = Method::Full;
    }

    pub(super) fn begin(
        &mut self,
        locked: &mut Locked<'_, '_>,
        request: &Request<'_>,
        mode: Mode,
        size: u64,
        count: usize,
    ) -> Result<(), Error> {
        if mode == Mode::Resolve
            || self.limit == 0
            || locked.pin.length > locked.maximum
            || self
                .cache
                .as_ref()
                .is_some_and(|cache| cache.invocation == request.invocation)
        {
            self.discard();
            return Ok(());
        }
        let file = usize::try_from(locked.pin.length).map_err(|_| Error::Overflow)?;
        let size = usize::try_from(size).map_err(|_| Error::Overflow)?;
        let required = Roots::required(file, size, count)?;
        if required <= self.limit {
            locked.proof = locked.host.continuity(locked.authority)?;
        }
        let Some(proof) = locked.proof else {
            self.discard();
            return Ok(());
        };
        let binding = Binding {
            pin: locked.pin,
            proof,
            actor: request.actor,
            audience: request.audience,
            release: request.release,
            definition: request.definition,
        };
        if self
            .cache
            .as_ref()
            .is_some_and(|cache| cache.binding != binding)
        {
            self.discard();
        }
        self.traffic.method = if self.cache.is_some() {
            Method::Reuse
        } else {
            Method::Establish
        };
        Ok(())
    }

    pub(super) fn establish(
        &mut self,
        locked: &Locked<'_, '_>,
        request: &Request<'_>,
        base: &Recovery,
        file: &Plain,
        meter: &mut Meter,
    ) -> Result<(), Error> {
        let Some(proof) = locked.proof else {
            return Ok(());
        };
        if let Some(cache) = &self.cache {
            if cache.decision != base.head.identifier {
                return Err(Error::Invalid);
            }
            return Ok(());
        }
        let count = base.pages.len();
        let retained = Roots::required(file.0.capacity(), base.image.as_bytes().len(), count)?;
        if retained > self.limit {
            return Err(Error::ContinuityLost);
        }
        self.cache = Some(purrdf_lex::allocation::try_boxed(Cache {
            binding: Binding {
                pin: locked.pin,
                proof,
                actor: request.actor,
                audience: request.audience,
                release: request.release,
                definition: request.definition,
            },
            decision: base.head.identifier,
            invocation: base.head.request.invocation,
            roots: Roots::build(base, meter)?,
            file: Plain(Vec::new()),
            retained,
        })?);
        Ok(())
    }

    pub(super) fn take_file(&mut self) -> Plain {
        Plain(
            self.cache
                .as_mut()
                .map_or_else(Vec::new, |c| std::mem::take(&mut c.file.0)),
        )
    }

    pub(super) fn roots_mut(&mut self) -> Option<&mut Roots> {
        self.cache.as_mut().map(|cache| &mut cache.roots)
    }

    pub(super) fn read(
        &self,
        release: &Release<'_>,
        locked: &mut Locked<'_, '_>,
        file: &mut Plain,
        key: Option<&mut super::EpochKey<'_>>,
        meter: &mut Meter,
    ) -> Result<Recovery, Error> {
        if let Some(cache) = &self.cache {
            locked.reserve_read(meter)?;
            release.walk(&file.0, key, false, Some((&cache.roots, locked)), meter)
        } else {
            *file = Plain(Vec::new());
            *file = locked.read(meter)?;
            release.read_accessed(&file.0, key, false, meter)
        }
    }

    pub(super) fn finish(
        &mut self,
        locked: &Locked<'_, '_>,
        file: Plain,
        head: &Head,
    ) -> Result<(), Error> {
        if let Some(cache) = &mut self.cache {
            cache.binding.proof = locked.proof.ok_or(Error::ContinuityLost)?;
            cache.roots.publishing = None;
            cache.file = file;
            cache.decision = head.identifier;
            cache.invocation = head.request.invocation;
            self.traffic.retained = cache.retained;
        }
        Ok(())
    }
}
