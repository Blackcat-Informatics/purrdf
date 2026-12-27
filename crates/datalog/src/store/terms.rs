// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Original lexical identities with explicit permanent or reclaiming ownership.

use super::{
    DictionaryError, DictionaryTerm, Memory, Resident, StorageError, TermDictionary, TermId,
    TermInterner, surface_hash, try_map_row,
};
use crate::allocation::{
    construct_in, flush_retired_bytes, grow_resident_array, record_factory_retirement,
    reserve_array_growth,
};
use core::fmt;
use purrdf_core::hash::{hash_table_retained_bound, reserve_table_with_memory};
use purrdf_lex::allocation::Admission;
use purrdf_lex::allocation::OrderedTable;

#[derive(Debug)]
pub(super) enum TermArena {
    Dense(Vec<String>),
    Sparse {
        values: OrderedTable<TermId, String>,
        next: u64,
    },
}

impl Default for TermArena {
    fn default() -> Self {
        Self::Dense(Vec::new())
    }
}

impl Clone for TermArena {
    fn clone(&self) -> Self {
        self.try_clone()
            .expect("cloning lexical ownership requires physical storage")
    }
}

impl TermArena {
    fn reclaiming() -> Self {
        Self::Sparse {
            values: OrderedTable::default(),
            next: 0,
        }
    }
    pub(super) fn len(&self) -> usize {
        match self {
            Self::Dense(values) => values.len(),
            Self::Sparse { values, .. } => values.len(),
        }
    }
    pub(super) fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub(super) fn next(&self) -> u64 {
        match self {
            Self::Dense(values) => values.len() as u64,
            Self::Sparse { next, .. } => *next,
        }
    }
    pub(super) fn get(&self, id: TermId) -> Option<&String> {
        match self {
            Self::Dense(values) => values.get(id.address().ok()?),
            Self::Sparse { values, .. } => values.get(&id),
        }
    }
    pub(super) fn reserve(&mut self) -> Result<(), StorageError> {
        match self {
            Self::Dense(values) => values
                .try_reserve(1)
                .map_err(|_| StorageError::AllocationFailed),
            Self::Sparse { values, .. } => {
                let bytes = values.storage_bytes()?;
                values.reserve_insert(&mut Memory::resume(&mut Resident, bytes))
            }
        }
    }
    pub(super) fn publish(&mut self, id: TermId, value: String) {
        assert_eq!(
            id.index(),
            self.next(),
            "only the original checked mint publishes a term"
        );
        match self {
            Self::Dense(values) => values.push(value),
            Self::Sparse { values, next } => {
                let bytes = values
                    .storage_bytes()
                    .expect("admitted lexical arena layout");
                assert!(
                    values
                        .insert(id, value, &mut Memory::resume(&mut Resident, bytes))
                        .expect("lexical metadata was reserved before publication")
                        .is_none()
                );
                *next += 1;
            }
        }
    }
    pub(super) fn pop(&mut self, id: TermId) -> String {
        match self {
            Self::Dense(values) => values.pop().expect("rolling back a newly minted term"),
            Self::Sparse { values, next } => {
                let value = values
                    .remove(&id)
                    .expect("only unpublished contiguous terms are rolled back");
                *next -= 1;
                value
            }
        }
    }
    pub(super) fn iter(&self) -> impl Iterator<Item = Result<(TermId, &String), StorageError>> {
        let dense = match self {
            Self::Dense(values) => Some(values.iter().enumerate()),
            Self::Sparse { .. } => None,
        };
        let sparse = match self {
            Self::Sparse { values, .. } => Some(values.ordered()),
            Self::Dense(_) => None,
        };
        dense
            .into_iter()
            .flatten()
            .map(|(index, value)| TermId::from_address(index).map(|id| (id, value)))
            .chain(
                sparse
                    .into_iter()
                    .flatten()
                    .map(|(&id, value)| Ok((id, value))),
            )
    }
    pub(super) fn into_reclaiming(self) -> Result<Self, StorageError> {
        let Self::Dense(values) = self else {
            return Ok(self);
        };
        let next = values.len() as u64;
        let mut owned = OrderedTable::default();
        let mut resident = Resident;
        let mut memory = Memory::new(&mut resident);
        for (index, value) in values.into_iter().enumerate() {
            let id = TermId::from_address(index)?;
            assert!(owned.insert(id, value, &mut memory)?.is_none());
        }
        Ok(Self::Sparse {
            values: owned,
            next,
        })
    }

    pub(super) fn try_clone(&self) -> Result<Self, StorageError> {
        let mut resident = Resident;
        let mut memory = Memory::new(&mut resident);
        match self {
            Self::Dense(values) => {
                let mut copy = Vec::new();
                memory.reserve(&mut copy, values.len())?;
                for value in values {
                    copy.push(memory.string(value)?);
                }
                Ok(Self::Dense(copy))
            }
            Self::Sparse { values, next } => {
                let mut copy = OrderedTable::default();
                for (&id, value) in values.ordered() {
                    let value = memory.string(value)?;
                    assert!(copy.insert(id, value, &mut memory)?.is_none());
                }
                Ok(Self::Sparse {
                    values: copy,
                    next: *next,
                })
            }
        }
    }
}

/// A reclaiming dictionary no longer owns the supplied original term identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TermExpired {
    /// Original logical identity; it is never reassigned to another spelling.
    pub id: TermId,
}
impl fmt::Display for TermExpired {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            out,
            "lexical term {:?} is not retained by this dictionary",
            self.id
        )
    }
}
impl std::error::Error for TermExpired {}
impl thin_rust_error::StructuredError for TermExpired {
    thin_rust_error::error_visit! {
        @record self { id } => "datalog-term-expired" { "id" => Unsigned(u128::from(self.id.index())) }
    }
}

/// Lexical ownership whose unused identities may be explicitly retired.
///
/// The permanent TermInterner keeps its original lifetime contract. This owner
/// shares the same interning implementation but stores only retained spellings.
/// Retirement is exclusive: its caller must first release every semantic use.
/// Raw IDs do not pin terms and an expired ID returns TermExpired on resolution.
#[derive(Debug, Clone)]
pub struct ReclaimingInterner {
    inner: TermInterner,
}
impl Default for ReclaimingInterner {
    fn default() -> Self {
        Self {
            inner: TermInterner {
                surfaces: TermArena::reclaiming(),
                ..TermInterner::default()
            },
        }
    }
}
impl ReclaimingInterner {
    /// Adopt an original permanent dictionary without copying spellings or IDs.
    ///
    /// # Errors
    /// Returns the original physical metadata allocation failure.
    pub fn from_permanent(mut inner: TermInterner) -> Result<Self, StorageError> {
        inner.surfaces = core::mem::take(&mut inner.surfaces).into_reclaiming()?;
        Ok(Self { inner })
    }

    /// Retire a term after its last semantic use has been released.
    ///
    /// # Errors
    /// Refuses an identity that this owner no longer retains.
    pub fn retire(&mut self, id: TermId) -> Result<(), TermExpired> {
        let value = self.inner.surfaces.get(id).ok_or(TermExpired { id })?;
        let bytes = value.len();
        self.inner
            .by_surface
            .find_entry(surface_hash(value), |candidate| *candidate == id)
            .expect("a retained lexical value has its original index entry")
            .remove();
        let TermArena::Sparse { values, .. } = &mut self.inner.surfaces else {
            unreachable!("reclaiming ownership always uses removable lexical metadata");
        };
        values.remove(&id).expect("the original retained value");
        self.inner.bytes -= bytes;
        Ok(())
    }
}

pub(super) trait InternOwner: TermDictionary<Id = TermId> {
    fn core(&self) -> &TermInterner;
    fn core_mut(&mut self) -> &mut TermInterner;
    fn validate_id(&self, id: TermId) -> Result<(), Self::Error>;
}

impl InternOwner for TermInterner {
    fn core(&self) -> &TermInterner {
        self
    }
    fn core_mut(&mut self) -> &mut TermInterner {
        self
    }
    fn validate_id(&self, id: TermId) -> Result<(), Self::Error> {
        let _ = self.resolve(id);
        Ok(())
    }
}
impl InternOwner for ReclaimingInterner {
    fn core(&self) -> &TermInterner {
        &self.inner
    }
    fn core_mut(&mut self) -> &mut TermInterner {
        &mut self.inner
    }
    fn validate_id(&self, id: TermId) -> Result<(), TermExpired> {
        self.inner
            .surfaces
            .get(id)
            .map(|_| ())
            .ok_or(TermExpired { id })
    }
}

pub(super) trait RowMint<D: TermDictionary> {
    fn transaction<A: Admission + ?Sized, T, const N: usize>(
        &mut self,
        dictionary: &mut D,
        terms: [DictionaryTerm<'_, D::Id>; N],
        memory: &mut Memory<'_, A>,
        validate: impl FnOnce(
            &D,
            [D::Id; N],
            &mut Memory<'_, A>,
        ) -> Result<T, DictionaryError<D::Error>>,
    ) -> Result<T, DictionaryError<D::Error>>;
}

pub(super) struct ResidentMint;

impl<D: TermDictionary> RowMint<D> for ResidentMint {
    fn transaction<A: Admission + ?Sized, T, const N: usize>(
        &mut self,
        dictionary: &mut D,
        terms: [DictionaryTerm<'_, D::Id>; N],
        memory: &mut Memory<'_, A>,
        validate: impl FnOnce(
            &D,
            [D::Id; N],
            &mut Memory<'_, A>,
        ) -> Result<T, DictionaryError<D::Error>>,
    ) -> Result<T, DictionaryError<D::Error>> {
        dictionary.with_interned(terms, |dictionary, ids| validate(dictionary, ids, memory))
    }
}

/// Mutable accounting state for a permanent native dictionary during owned model publication.
/// The caller supplied the seed, so its resident backing is not refunded from this account.
#[derive(Debug, Default)]
pub(crate) struct OwnedTermMint {
    owns_slots: bool,
    owns_table: bool,
    retired: usize,
}

impl RowMint<TermInterner> for OwnedTermMint {
    fn transaction<A: Admission + ?Sized, T, const N: usize>(
        &mut self,
        dictionary: &mut TermInterner,
        terms: [DictionaryTerm<'_, TermId>; N],
        memory: &mut Memory<'_, A>,
        validate: impl FnOnce(
            &TermInterner,
            [TermId; N],
            &mut Memory<'_, A>,
        ) -> Result<T, DictionaryError<core::convert::Infallible>>,
    ) -> Result<T, DictionaryError<core::convert::Infallible>> {
        flush_retired_bytes(&mut self.retired, memory)?;
        let mut terms_memory = TermMemory::Original { mint: self, memory };
        intern_transaction_with(
            dictionary,
            terms,
            &mut terms_memory,
            |dictionary, ids, memory| {
                let TermMemory::Original { memory, .. } = memory else {
                    unreachable!("the model retains its original term owner");
                };
                validate(dictionary, ids, memory)
            },
        )
    }
}

pub(super) enum TermMemory<'a, 's, A: Admission + ?Sized> {
    Resident,
    Original {
        mint: &'a mut OwnedTermMint,
        memory: &'a mut Memory<'s, A>,
    },
}

impl<A: Admission + ?Sized> TermMemory<'_, '_, A> {
    pub(super) fn admit_term(
        &mut self,
        dictionary: &mut TermInterner,
        surface: &str,
    ) -> Result<String, StorageError> {
        let Self::Original { mint, memory } = self else {
            dictionary.surfaces.reserve()?;
            let surfaces = &dictionary.surfaces;
            dictionary
                .by_surface
                .try_reserve(1, |&id| {
                    surface_hash(surfaces.get(id).expect("a retained indexed surface"))
                })
                .map_err(|_| StorageError::AllocationFailed)?;
            return Memory::new(&mut Resident).string(surface);
        };
        let TermArena::Dense(slots) = &mut dictionary.surfaces else {
            unreachable!("the source-owned model uses permanent dense term IDs");
        };
        let required = slots
            .len()
            .checked_add(1)
            .ok_or(StorageError::SizeOverflow)?;
        if required > slots.capacity() {
            if mint.owns_slots {
                reserve_array_growth(slots, required, memory, &mut mint.retired)?;
            } else {
                grow_resident_array(slots, required, memory, &mut mint.retired)?;
                mint.owns_slots = true;
            }
        }
        let surfaces = &dictionary.surfaces;
        let table = &mut dictionary.by_surface;
        let hash =
            |&id: &TermId| surface_hash(surfaces.get(id).expect("a retained indexed surface"));
        if required > table.capacity() {
            if mint.owns_table {
                let old = hash_table_retained_bound(table).ok_or(StorageError::SizeOverflow)?;
                let before = memory.admitted_bytes();
                let result = reserve_table_with_memory(table, required, hash, memory);
                if result.is_err() {
                    let next =
                        hash_table_retained_bound(table).ok_or(StorageError::SizeOverflow)?;
                    record_factory_retirement(
                        &mut mint.retired,
                        before,
                        old,
                        next,
                        memory.admitted_bytes(),
                    );
                }
                result?;
            } else {
                // This is the first owned layout. The displaced seed index is
                // resident and cannot be refunded from the original account.
                let replacement = construct_in(memory, &mut mint.retired, |memory| {
                    let mut replacement = super::HashTable::new();
                    if memory.admission().progress_enabled() {
                        memory.admission_mut().checkpoint(table.len() as u64)?;
                    }
                    reserve_table_with_memory(&mut replacement, required, hash, memory)?;
                    for &id in table.iter() {
                        replacement.insert_unique(hash(&id), id, hash);
                    }
                    Ok(replacement)
                })?;
                *table = replacement;
                mint.owns_table = true;
            }
        }
        construct_in(memory, &mut mint.retired, |memory| {
            memory.string_with_progress(surface)
        })
    }

    pub(super) fn retire_term(&mut self, value: String) {
        if let Self::Original { mint, memory } = self {
            let bytes = value.capacity();
            if memory.release_string(value).is_err() {
                // The string has died, but a refused shrink remains charged.
                mint.retired = mint
                    .retired
                    .checked_add(bytes)
                    .expect("retired term bytes fit their grant");
            }
        }
    }
}

pub(super) fn intern_transaction<O: InternOwner, T, const N: usize>(
    owner: &mut O,
    terms: [DictionaryTerm<'_, TermId>; N],
    validate: impl FnOnce(&O, [TermId; N]) -> Result<T, DictionaryError<O::Error>>,
) -> Result<T, DictionaryError<O::Error>> {
    intern_transaction_with(
        owner,
        terms,
        &mut TermMemory::<Resident>::Resident,
        |owner, ids, _| validate(owner, ids),
    )
}

fn intern_transaction_with<O: InternOwner, A: Admission + ?Sized, T, const N: usize>(
    owner: &mut O,
    terms: [DictionaryTerm<'_, TermId>; N],
    memory: &mut TermMemory<'_, '_, A>,
    validate: impl FnOnce(
        &O,
        [TermId; N],
        &mut TermMemory<'_, '_, A>,
    ) -> Result<T, DictionaryError<O::Error>>,
) -> Result<T, DictionaryError<O::Error>> {
    let checkpoint = owner.core().surfaces.next();
    let result = (|| {
        let ids = try_map_row(terms, |term| match term {
            DictionaryTerm::Id(id) => {
                owner.validate_id(id).map_err(DictionaryError::Source)?;
                Ok(id)
            }
            DictionaryTerm::Surface(surface) => owner
                .core_mut()
                .intern_with(surface, memory)
                .map_err(DictionaryError::Storage),
        })?;
        validate(owner, ids, memory)
    })();
    if result.is_err() {
        owner
            .core_mut()
            .rollback_to(checkpoint, memory)
            .map_err(DictionaryError::Storage)?;
    }
    result
}

impl TermDictionary for ReclaimingInterner {
    type Id = TermId;
    type Error = TermExpired;
    type Lexical<'a> = &'a str;
    fn lookup_term(&self, surface: &str) -> Result<Option<TermId>, TermExpired> {
        Ok(self.inner.lookup(surface))
    }
    fn resolve_term(&self, id: TermId) -> Result<&str, TermExpired> {
        self.inner
            .surfaces
            .get(id)
            .map(String::as_str)
            .ok_or(TermExpired { id })
    }
    fn compare_terms(
        &self,
        a: DictionaryTerm<'_, TermId>,
        b: DictionaryTerm<'_, TermId>,
    ) -> Result<core::cmp::Ordering, TermExpired> {
        crate::dictionary::compare_lexical_terms(self, a, b)
    }
    fn with_interned<T, const N: usize>(
        &mut self,
        terms: [DictionaryTerm<'_, TermId>; N],
        validate: impl FnOnce(&Self, [TermId; N]) -> Result<T, DictionaryError<TermExpired>>,
    ) -> Result<T, DictionaryError<TermExpired>> {
        intern_transaction(self, terms, validate)
    }
    fn check_read(&self) -> Result<(), TermExpired> {
        Ok(())
    }
    fn term_count(&self) -> u64 {
        self.inner.len() as u64
    }
    fn resident_bytes(&self) -> usize {
        self.inner.byte_len()
    }
}

impl crate::dictionary::ReclaimDictionary for ReclaimingInterner {
    fn owned_terms(&self) -> impl Iterator<Item = TermId> + '_ {
        let TermArena::Sparse { values, .. } = &self.inner.surfaces else {
            unreachable!("reclaiming ownership always uses removable lexical metadata");
        };
        values.ordered().map(|(&id, _)| id)
    }

    fn owned_term_scan_work(&self) -> Result<usize, StorageError> {
        let TermArena::Sparse { values, .. } = &self.inner.surfaces else {
            unreachable!("reclaiming ownership always uses removable lexical metadata");
        };
        values
            .storage_bytes()?
            .checked_add(1)
            .ok_or(StorageError::SizeOverflow)
    }

    fn release_term(&mut self, id: TermId) -> Result<(), DictionaryError<TermExpired>> {
        self.retire(id).map_err(DictionaryError::Source)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn original_native_mint_refuses_and_rolls_back_without_renumbering_the_seed() {
        use purrdf_lex::allocation::Ceiling;
        let mut dictionary = TermInterner::default();
        let seed = dictionary.intern("seed").unwrap();
        let mut mint = OwnedTermMint::default();
        let mut ceiling = Ceiling(0);
        let mut memory = Memory::new(&mut ceiling);
        let source = [
            DictionaryTerm::Id(seed),
            DictionaryTerm::Surface("fresh"),
            DictionaryTerm::Surface("fresh"),
        ];
        let refused = mint.transaction(&mut dictionary, source, &mut memory, |_, ids, _| Ok(ids));
        assert_eq!(
            refused,
            Err(DictionaryError::Storage(StorageError::AdmissionFailed))
        );
        assert!(dictionary.lookup("fresh").is_none());
        assert_eq!(memory.admitted_bytes(), 0);

        memory.admission_mut().0 = usize::MAX;
        let refused = mint.transaction(
            &mut dictionary,
            source,
            &mut memory,
            |original, ids, memory| {
                assert_eq!(ids[0], seed);
                assert_eq!(original.resolve(ids[1]), "fresh");
                assert_eq!(ids[1], ids[2]);
                assert_eq!(memory.admitted_bytes(), "fresh".len());
                Err::<(), _>(DictionaryError::Storage(StorageError::AdmissionFailed))
            },
        );
        assert_eq!(
            refused,
            Err(DictionaryError::Storage(StorageError::AdmissionFailed))
        );
        assert!(dictionary.lookup("fresh").is_none());
        assert_eq!(memory.admitted_bytes(), 0);

        let ids = mint
            .transaction(&mut dictionary, source, &mut memory, |_, ids, _| Ok(ids))
            .unwrap();
        assert_eq!(ids[0], seed);
        assert_eq!(ids[1].index(), seed.index() + 1);
        assert_eq!(ids[1], ids[2]);
        let mut surfaces = "fresh".len();
        for n in 0..32 {
            let name = format!("fresh/{n}");
            mint.transaction(
                &mut dictionary,
                [DictionaryTerm::Surface(&name)],
                &mut memory,
                |_, ids, _| Ok(ids),
            )
            .unwrap();
            surfaces += name.len();
        }
        let TermArena::Dense(slots) = &dictionary.surfaces else {
            panic!("the source dictionary remains dense");
        };
        let bytes = slots.capacity() * size_of::<String>()
            + hash_table_retained_bound(&dictionary.by_surface).unwrap()
            + surfaces;
        assert_eq!(dictionary.lookup("seed"), Some(seed));
        assert_eq!(memory.admitted_bytes(), bytes);
        drop(dictionary);
        memory.release_bytes(bytes).unwrap();
        assert_eq!(memory.admitted_bytes(), 0);
    }

    #[test]
    fn fresh_lexical_churn_reuses_storage_without_reusing_identities() {
        let mut dictionary = ReclaimingInterner::default();
        let [anchor] = dictionary
            .with_interned([DictionaryTerm::Surface("anchor")], |_, ids| Ok(ids))
            .unwrap();
        let mut previous = anchor;
        let mut capacity = None;
        for index in 0..4096 {
            let surface = format!("fresh-{index}");
            let [id] = dictionary
                .with_interned([DictionaryTerm::Surface(&surface)], |_, ids| Ok(ids))
                .unwrap();
            assert!(id > previous);
            previous = id;
            assert_eq!(dictionary.resolve_term(id).unwrap(), surface);
            dictionary.retire(id).unwrap();
            assert_eq!(dictionary.resolve_term(id), Err(TermExpired { id }));
            assert_eq!(dictionary.lookup_term(&surface).unwrap(), None);
            assert_eq!(dictionary.term_count(), 1);
            assert_eq!(dictionary.resident_bytes(), "anchor".len());
            assert_eq!(dictionary.resolve_term(anchor).unwrap(), "anchor");
            let TermArena::Sparse { values, .. } = &dictionary.inner.surfaces else {
                unreachable!()
            };
            let actual = values.storage_bytes().unwrap();
            assert_eq!(
                *capacity.get_or_insert(actual),
                actual,
                "physical metadata follows concurrent ownership"
            );
        }
        let mut copy = dictionary.clone();
        assert_eq!(copy.resolve_term(anchor).unwrap(), "anchor");
        assert_eq!(
            copy.resolve_term(previous),
            Err(TermExpired { id: previous })
        );
        let [next] = copy
            .with_interned([DictionaryTerm::Surface("after-clone")], |_, ids| Ok(ids))
            .unwrap();
        assert!(
            next > previous,
            "cloning preserves the original logical mint extent"
        );
    }

    #[test]
    fn expired_input_and_refused_publication_leave_no_new_lexical_payload() {
        let mut dictionary = ReclaimingInterner::default();
        let [old] = dictionary
            .with_interned([DictionaryTerm::Surface("old")], |_, ids| Ok(ids))
            .unwrap();
        dictionary.retire(old).unwrap();
        let result = dictionary.with_interned(
            [DictionaryTerm::Surface("new"), DictionaryTerm::Id(old)],
            |_, ids| Ok(ids),
        );
        assert!(matches!(result, Err(DictionaryError::Source(TermExpired { id })) if id == old));
        assert_eq!(dictionary.term_count(), 0);
        assert_eq!(dictionary.lookup_term("new").unwrap(), None);
        let result: Result<(), _> = dictionary
            .with_interned([DictionaryTerm::Surface("refused")], |_, _| {
                Err(DictionaryError::Storage(StorageError::AdmissionFailed))
            });
        assert!(matches!(
            result,
            Err(DictionaryError::Storage(StorageError::AdmissionFailed))
        ));
        assert_eq!(dictionary.lookup_term("refused").unwrap(), None);
        assert_eq!(dictionary.resident_bytes(), 0);
    }
}
