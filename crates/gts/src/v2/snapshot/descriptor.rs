// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P10 §8.6 descriptor lookup and local catalog certification.

pub(super) mod pages;
pub(super) mod query;

use super::catalog::{FANOUT, MAX_LEVEL, parse_page_location};
use super::{
    SnapshotBinding, SnapshotError, SnapshotLocation, SnapshotRangeInput, SnapshotReader,
    SnapshotRole, SnapshotSelection,
};
use crate::v2::fields::{Fields, push};

/// A contradiction in the descriptor catalog of a selected manifest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CatalogProblem {
    /// A key has the wrong shape or contains a code outside its wire range.
    Key,
    /// Keys repeat or violate strict unsigned byte order.
    Order,
    /// A page has no children or exceeds the maximum fanout.
    Children,
    /// A primary target has an empty, unordered or out-of-range class list.
    Classes,
    /// A child level, minimum or inherited upper bound disagrees with its parent.
    Fence,
    /// The required primary entries imply another mask.
    Mask,
    /// A required entry lacks a projection or a secondary entry has no required primary.
    Projection,
    /// Coverage, decoded length or payload digest differs across the two indexes.
    Identity,
}

impl thin_rust_error::StructuredError for CatalogProblem {
    thin_rust_error::error_visit! {
        Key => "gts-catalog-key" {},
        Order => "gts-catalog-order" {},
        Children => "gts-catalog-children" {},
        Classes => "gts-catalog-classes" {},
        Fence => "gts-catalog-fence" {},
        Mask => "gts-catalog-mask" {},
        Projection => "gts-catalog-projection" {},
        Identity => "gts-catalog-identity" {}
    }
}

/// A descriptor occurrence in the selected layout. Its coverage is a claim.
/// Authenticate the payload with [`SnapshotReader::read_block`] and verify the
/// coverage law for the selected binding before using it to remove rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DescriptorRef {
    /// Kind code in the P10 table.
    pub kind: u8,
    /// Payload revision.
    pub revision: u8,
    /// Claimed coverage law.
    pub coverage: u64,
    /// Role-2 payload relative to the enclosing representation.
    pub payload: SnapshotLocation,
}

/// An authenticated descriptor block. Neither the payload grammar nor its
/// usefulness for a query follows from successful authentication.
#[derive(Debug)]
pub struct DescriptorBlock {
    block: super::SnapshotBlock,
    location: SnapshotLocation,
    depth: u8,
}

fn descriptor_block<R: SnapshotRangeInput>(
    reader: &mut SnapshotReader<R>,
    location: SnapshotLocation,
) -> Result<super::SnapshotBlock, SnapshotError> {
    match reader.read_block(location, SnapshotRole::Block) {
        Err(SnapshotError::Withheld) => Err(SnapshotError::DescriptorWithheld(location)),
        Err(SnapshotError::Capacity) => Err(SnapshotError::DescriptorCapacity(location)),
        other => other,
    }
}

impl DescriptorRef {
    /// Compare the claim shared by primary and secondary catalog entries
    /// under P10 QS-12. Packing may change the offset and encoded length.
    /// Authenticate the located bytes and check the selection separately.
    #[must_use]
    pub fn same_claim(self, other: Self) -> bool {
        self.kind == other.kind
            && self.revision == other.revision
            && self.coverage == other.coverage
            && self.payload.digest == other.payload.digest
            && self.payload.decoded == other.payload.decoded
    }

    /// Read and authenticate the descriptor root at the catalog location.
    ///
    /// # Errors
    /// Returns a role, identity, extent, capacity or transport failure.
    pub fn read_payload<R: SnapshotRangeInput>(
        &self,
        reader: &mut SnapshotReader<R>,
    ) -> Result<DescriptorBlock, SnapshotError> {
        if pages::policy(self.kind, self.revision).is_some() {
            super::catalog::check_page_size(self.payload.encoded, self.payload.decoded)?;
        }
        Ok(DescriptorBlock {
            block: descriptor_block(reader, self.payload)?,
            location: self.payload,
            depth: 0,
        })
    }
}

impl DescriptorBlock {
    /// Decoded body excluding the native role wrapper.
    #[must_use]
    pub fn body(&self) -> &[u8] {
        self.block.body()
    }

    /// Follow one four-field located reference from this body. Supply the
    /// byte range of the exact encoded field within [`Self::body`].
    ///
    /// # Errors
    /// Rejects a third nested reference, malformed or overlapping locations
    /// and any failure to admit, fetch or authenticate the referenced block.
    pub fn read_child<R: SnapshotRangeInput>(
        &self,
        reader: &mut SnapshotReader<R>,
        reference: core::ops::Range<usize>,
    ) -> Result<Self, SnapshotError> {
        let mut fields = Fields::new(self.body().get(reference).ok_or(SnapshotError::Extent)?);
        let location = SnapshotLocation::parse(&mut fields, self.location.start)?;
        fields.finish()?;
        self.child_at(reader, location)
    }

    fn child_at<R: SnapshotRangeInput>(
        &self,
        reader: &mut SnapshotReader<R>,
        location: SnapshotLocation,
    ) -> Result<Self, SnapshotError> {
        let depth = next_depth(self.depth)?;
        Ok(Self {
            block: descriptor_block(reader, location)?,
            location,
            depth,
        })
    }
}

fn next_depth(depth: u8) -> Result<u8, SnapshotError> {
    if depth >= 2 {
        return Err(SnapshotError::Structure);
    }
    Ok(depth + 1)
}

/// Scope that a detached descriptor attestation must cover under P10 QS-13.
/// The caller independently authenticates the assertion and its coverage law.
/// Equality checks scope alone and cannot authorize an exclusion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DescriptorScope {
    /// State name in the selected history.
    pub state: [u8; 32],
    /// Projection of the named state.
    pub variant: super::ProjectionVariant,
    /// Audience code of the selected projection.
    pub audience: u64,
    /// Projected dataset digest.
    pub dataset: [u8; 32],
    /// Layout manifest payload pin.
    pub manifest: [u8; 32],
    /// Descriptor kind.
    pub kind: u8,
    /// Descriptor revision.
    pub revision: u8,
    /// Payload digest.
    pub payload: [u8; 32],
    /// Coverage law code.
    pub coverage: u64,
}

impl DescriptorScope {
    /// Compare this authorized scope with a selected descriptor and its
    /// binding. A mismatch leaves the descriptor candidate-only.
    #[must_use]
    pub fn covers(
        &self,
        binding: SnapshotBinding,
        dataset: [u8; 32],
        audience: u64,
        entry: DescriptorRef,
    ) -> bool {
        self.state == binding.state
            && self.variant == binding.variant
            && self.audience == audience
            && self.dataset == dataset
            && self.manifest == binding.manifest.digest
            && self.kind == entry.kind
            && self.revision == entry.revision
            && self.payload == entry.payload.digest
            && self.coverage == entry.coverage
    }
}

/// A primary descriptor entry. Unknown codes carry no authority to prune.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DescriptorEntry {
    /// Published payload and coverage claim.
    pub descriptor: DescriptorRef,
    /// Requirement code, 1 for required or 2 for advisory.
    pub requirement: u64,
    /// Bit `c - 1` names served class `c`.
    pub classes: u64,
}

impl DescriptorEntry {
    /// Whether the requirement, coverage and served classes use only the
    /// P10 policy codes. Check kind, revision and payload support separately.
    #[must_use]
    pub const fn known_policy(&self) -> bool {
        matches!(self.requirement, 1 | 2)
            && matches!(self.descriptor.coverage, 1..=4)
            && self.classes & !0x3f == 0
    }
}

/// Local proof of routing, mask and complete secondary projection for a pair
/// of payload pins. It establishes no payload semantics or source derivation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CatalogCertificate {
    manifest: [u8; 32],
    catalog: [u8; 32],
    // A secondary entry omits the complete class list. Carry the classes
    // affected by an unimplemented value through certified prefix scans.
    unsupported: u64,
    invalid_payload: u64,
}

/// Caller limits for records retained during discovery. Page reads are
/// separately bounded by the reader's [`super::SnapshotBounds`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DescriptorLimits {
    /// Required primary entries held to check the secondary projection.
    /// A matching certificate avoids this storage.
    pub primaries: usize,
    /// Maximum matching descriptors returned for the requested class.
    pub matches: usize,
}

/// Complete catalog discovery for one class, before opening the payloads.
#[derive(Debug)]
pub struct DescriptorDiscovery {
    /// Located required descriptors, in kind and revision order.
    pub descriptors: Vec<DescriptorRef>,
    /// Reusable local proof, absent when the manifest carries no catalog.
    pub certificate: Option<CatalogCertificate>,
}

// Derived order is the unsigned wire order, with all primaries first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Key {
    Primary(u8, u8),
    Secondary(u8, u8, u8),
}

impl Key {
    fn parse(bytes: &[u8]) -> Result<Self, SnapshotError> {
        match *bytes {
            [1, kind @ 1..=u8::MAX, revision @ 1..=u8::MAX] => Ok(Self::Primary(kind, revision)),
            [
                2,
                class @ 1..=64,
                kind @ 1..=u8::MAX,
                revision @ 1..=u8::MAX,
            ] => Ok(Self::Secondary(class, kind, revision)),
            _ => Err(SnapshotError::Catalog(CatalogProblem::Key)),
        }
    }
}

#[derive(Clone, Copy)]
enum Target {
    Page(SnapshotLocation),
    Primary(DescriptorEntry),
    Secondary(u8, DescriptorRef),
}

fn served(f: &mut Fields<'_>) -> Result<u64, SnapshotError> {
    let n = f.array()?;
    if !(1..=64).contains(&n) {
        return Err(SnapshotError::Catalog(CatalogProblem::Classes));
    }
    let mut previous = 0;
    let mut mask = 0;
    for _ in 0..n {
        let class = f.uint()?;
        if class <= previous || class > 64 {
            return Err(SnapshotError::Catalog(CatalogProblem::Classes));
        }
        mask |= 1_u64 << (class - 1);
        previous = class;
    }
    Ok(mask)
}

fn leaf(f: &mut Fields<'_>, key: Key, start: u64) -> Result<Target, SnapshotError> {
    match key {
        Key::Primary(kind, revision) => {
            f.record(4)?;
            let requirement = f.uint()?;
            let coverage = f.uint()?;
            let classes = served(f)?;
            let payload = SnapshotLocation::parse(f, start)?;
            Ok(Target::Primary(DescriptorEntry {
                descriptor: DescriptorRef {
                    kind,
                    revision,
                    coverage,
                    payload,
                },
                requirement,
                classes,
            }))
        }
        Key::Secondary(class, kind, revision) => {
            f.record(2)?;
            Ok(Target::Secondary(
                class,
                DescriptorRef {
                    kind,
                    revision,
                    coverage: f.uint()?,
                    payload: SnapshotLocation::parse(f, start)?,
                },
            ))
        }
    }
}

#[derive(Clone, Copy)]
struct Page {
    location: SnapshotLocation,
    level: Option<u64>,
    lower: Option<Key>,
    upper: Option<Key>,
}

impl Page {
    fn read<R: SnapshotRangeInput>(
        self,
        reader: &mut SnapshotReader<R>,
    ) -> Result<(u64, Vec<(Key, Target)>), SnapshotError> {
        let block = descriptor_block(reader, self.location)?;
        self.parse(block.body())
    }

    fn parse(self, body: &[u8]) -> Result<(u64, Vec<(Key, Target)>), SnapshotError> {
        let mut f = Fields::new(body);
        f.record(3)?;
        if f.uint()? != 4 {
            return Err(SnapshotError::Structure);
        }
        let level = f.uint()?;
        if level >= MAX_LEVEL || self.level.is_some_and(|expected| level != expected) {
            return Err(SnapshotError::Catalog(CatalogProblem::Fence));
        }
        let count = usize::try_from(f.array()?).map_err(|_| SnapshotError::Structure)?;
        if !(1..=FANOUT).contains(&count) {
            return Err(SnapshotError::Catalog(CatalogProblem::Children));
        }
        let mut entries = Vec::new();
        entries.try_reserve_exact(count)?;
        for i in 0..count {
            f.record(2)?;
            let key = Key::parse(f.bytes()?)?;
            if entries.last().is_some_and(|&(last, _)| last >= key) {
                return Err(SnapshotError::Catalog(CatalogProblem::Order));
            }
            if (i == 0 && self.lower.is_some_and(|min| min != key))
                || self.upper.is_some_and(|max| key >= max)
            {
                return Err(SnapshotError::Catalog(CatalogProblem::Fence));
            }
            let target = if level == 0 {
                leaf(&mut f, key, self.location.start)?
            } else {
                Target::Page(parse_page_location(&mut f, self.location.start)?)
            };
            entries.push((key, target));
        }
        f.finish()?;
        Ok((level, entries))
    }
}

#[derive(Clone, Copy)]
enum Search {
    All,
    Exact(Key),
    Required(u8),
}

impl Search {
    fn intersects(self, low: Key, high: Option<Key>) -> bool {
        match self {
            Self::All => true,
            Self::Exact(key) => low <= key && high.is_none_or(|end| key < end),
            Self::Required(class) => {
                low <= Key::Secondary(class, u8::MAX, u8::MAX)
                    && high.is_none_or(|end| Key::Secondary(class, 0, 0) < end)
            }
        }
    }
}

fn visit<R: SnapshotRangeInput>(
    reader: &mut SnapshotReader<R>,
    root: SnapshotLocation,
    search: Search,
    mut observe: impl FnMut(Target) -> Result<(), SnapshotError>,
) -> Result<(), SnapshotError> {
    let mut pending = Vec::new();
    push(
        &mut pending,
        Page {
            location: root,
            level: None,
            lower: None,
            upper: None,
        },
    )?;
    while let Some(page) = pending.pop() {
        let (level, entries) = page.read(reader)?;
        if level == 0 {
            for (key, target) in entries {
                if match search {
                    Search::All => true,
                    Search::Exact(wanted) => key == wanted,
                    Search::Required(class) => matches!(key, Key::Secondary(c, ..) if c == class),
                } {
                    observe(target).map_err(|cause| match cause {
                        SnapshotError::Capacity => SnapshotError::DescriptorCapacity(page.location),
                        other => other,
                    })?;
                }
            }
        } else {
            // Queue in reverse so each leaf follows its predecessor. Exact
            // minima and disjoint half-open fences enforce global uniqueness.
            let mut upper = page.upper;
            for (key, target) in entries.into_iter().rev() {
                let Target::Page(location) = target else {
                    return Err(SnapshotError::Structure);
                };
                if search.intersects(key, upper) {
                    push(
                        &mut pending,
                        Page {
                            location,
                            level: Some(level - 1),
                            lower: Some(key),
                            upper,
                        },
                    )?;
                }
                upper = Some(key);
            }
        }
    }
    Ok(())
}

// At most one record per distinct required primary. Consume its class
// bits as the secondary entries arrive in the same traversal.
#[derive(Default)]
struct Projection {
    pending: Vec<(DescriptorRef, u64)>,
    mask: u64,
    unsupported: u64,
    invalid_payload: u64,
}

impl Projection {
    fn observe(&mut self, target: Target, max_primaries: usize) -> Result<(), SnapshotError> {
        match target {
            Target::Primary(entry) => match entry.requirement {
                1 => {
                    if self.pending.len() == max_primaries {
                        return Err(SnapshotError::Capacity);
                    }
                    self.mask |= entry.classes;
                    if !entry.known_policy() {
                        self.unsupported |= entry.classes;
                    } else if entry.paged_mismatch() {
                        self.invalid_payload |= entry.classes;
                    }
                    push(&mut self.pending, (entry.descriptor, entry.classes))?;
                }
                2 => {}
                code => return Err(SnapshotError::UnsupportedRequirement(code)),
            },
            Target::Secondary(class, entry) => {
                let bit = 1_u64 << (class - 1);
                let index = self
                    .pending
                    .binary_search_by_key(&(entry.kind, entry.revision), |(d, _)| {
                        (d.kind, d.revision)
                    })
                    .map_err(|_| SnapshotError::Catalog(CatalogProblem::Projection))?;
                let (primary, remaining) = &mut self.pending[index];
                if *remaining & bit == 0 {
                    return Err(SnapshotError::Catalog(CatalogProblem::Projection));
                }
                if !primary.same_claim(entry) {
                    return Err(SnapshotError::Catalog(CatalogProblem::Identity));
                }
                *remaining &= !bit;
            }
            Target::Page(_) => return Err(SnapshotError::Structure),
        }
        Ok(())
    }

    fn finish(self, mask: u64) -> Result<(), SnapshotError> {
        if self.mask != mask {
            return Err(SnapshotError::Catalog(CatalogProblem::Mask));
        }
        if self.pending.iter().any(|&(_, remaining)| remaining != 0) {
            return Err(SnapshotError::Catalog(CatalogProblem::Projection));
        }
        Ok(())
    }
}

impl SnapshotSelection {
    /// Locate the primary descriptor for a kind and revision. Reads one
    /// catalog path and returns `None` on absence. The caller decides whether
    /// to fetch the payload. This lookup cannot certify required discovery.
    ///
    /// # Errors
    /// Returns failed range, capacity, structure or authentication checks.
    pub fn lookup_descriptor<R: SnapshotRangeInput>(
        &self,
        reader: &mut SnapshotReader<R>,
        kind: u8,
        revision: u8,
    ) -> Result<Option<DescriptorEntry>, SnapshotError> {
        let Some((_, root)) = self.descriptor_catalog() else {
            return Ok(None);
        };
        let mut found = None;
        visit(
            reader,
            root,
            Search::Exact(Key::Primary(kind, revision)),
            |target| {
                let Target::Primary(entry) = target else {
                    return Err(SnapshotError::Structure);
                };
                found = Some(entry);
                Ok(())
            },
        )?;
        Ok(found)
    }

    /// Discover the required descriptors for class 1 through 64.
    /// Without matching local evidence, verify every page and both indexes
    /// in one pass. With a certificate for these pins, a clear mask bit
    /// settles absence immediately. A set bit requires the class prefix.
    /// A complete discovery grants no permission to prune a core scan.
    ///
    /// # Errors
    /// Returns structure for an invalid class and the cause of a failed
    /// catalog check. Withheld pages identify the missing block. An exhausted
    /// local certification budget identifies the root. With a certificate,
    /// capacity failures identify the deciding page. Neither proves absence.
    pub fn required_descriptors<R: SnapshotRangeInput>(
        &self,
        reader: &mut SnapshotReader<R>,
        class: u8,
        limits: DescriptorLimits,
        certificate: Option<&CatalogCertificate>,
    ) -> Result<DescriptorDiscovery, SnapshotError> {
        if !(1..=64).contains(&class) {
            return Err(SnapshotError::Structure);
        }
        let mut descriptors = Vec::new();
        let Some((mask, root)) = self.descriptor_catalog() else {
            return Ok(DescriptorDiscovery {
                descriptors,
                certificate: None,
            });
        };
        let mut pins = CatalogCertificate {
            manifest: self.binding().manifest.digest,
            catalog: root.digest,
            unsupported: 0,
            invalid_payload: 0,
        };
        let matching = certificate
            .filter(|cert| cert.manifest == pins.manifest && cert.catalog == pins.catalog);
        let certified = matching.is_some();
        if let Some(proof) = matching {
            pins = *proof;
        }
        let required = mask & (1_u64 << (class - 1)) != 0;
        if !certified || required {
            let search = if certified {
                Search::Required(class)
            } else {
                Search::All
            };
            let mut projection = Projection::default();
            let result = visit(reader, root, search, |target| {
                if !certified {
                    projection.observe(target, limits.primaries)?;
                }
                if let Target::Secondary(c, entry) = target
                    && c == class
                {
                    if descriptors.len() == limits.matches {
                        return Err(SnapshotError::Capacity);
                    }
                    push(&mut descriptors, entry)?;
                }
                Ok(())
            });
            if !certified && matches!(result, Err(SnapshotError::DescriptorCapacity(_))) {
                return Err(SnapshotError::DescriptorCapacity(root));
            }
            result?;
            if !certified {
                pins.unsupported = projection.unsupported;
                pins.invalid_payload = projection.invalid_payload;
                projection.finish(mask)?;
            }
            if required && descriptors.is_empty() {
                return Err(SnapshotError::Catalog(CatalogProblem::Projection));
            }
        }
        Ok(DescriptorDiscovery {
            descriptors,
            certificate: Some(pins),
        })
    }
}

// The supplier's negative controls measure the entries a prefix-only
// traversal would miss. Keep this observation outside the discovery API.
#[cfg(test)]
pub(in crate::v2) fn prefix_count<R: SnapshotRangeInput>(
    reader: &mut SnapshotReader<R>,
    root: SnapshotLocation,
    class: u8,
) -> Result<usize, SnapshotError> {
    let mut count = 0;
    visit(reader, root, Search::Required(class), |_| {
        count += 1;
        Ok(())
    })?;
    Ok(count)
}

#[cfg(test)]
pub(in crate::v2) mod shapes;
