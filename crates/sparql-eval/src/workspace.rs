// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Execution-owned admission, shared by nested work and retained publication.

use std::sync::Mutex;

use purrdf_core::{
    OwnedWorkspaceReservation,
    small::{Shared, SharedView},
};

use crate::EvalError;

mod ordered;
pub use ordered::{AdmittedOrderedMap, AdmittedOrderedSet};
mod boxed;
pub use boxed::WorkspaceBox;
mod array;
pub use array::WorkspaceArray;

fn append_capacity<T>(len: usize, capacity: usize, additional: usize) -> Result<usize, EvalError> {
    // This is also the already-reserved row append path. Construct the owning
    // error only on overflow, so successful appends need no error drop glue.
    let Some(required) = len.checked_add(additional) else {
        return Err(EvalError::WorkspaceBoundOverflow);
    };
    purrdf_lex::allocation::growth_capacity::<T>(capacity, required)
        .map_err(|_| EvalError::WorkspaceBoundOverflow)
}

/// Shared execution controls keep their actual payload and admission together.
/// A caller-provided Arc remains caller-owned; native controls use the same
/// immutable, fallible Shared home as rows and parsed values.
#[derive(Debug)]
pub struct SharedWorkspace<T>(SharedWorkspaceStorage<T>);

#[derive(Debug)]
enum SharedWorkspaceStorage<T> {
    Caller(std::sync::Arc<T>),
    Native(NativeSharedWorkspace<T>),
}

/// Native-only controls retain admission without a caller-ownership tag.
#[derive(Debug)]
pub(crate) struct NativeSharedWorkspace<T>(Shared<SharedWorkspacePayload<T>>);

/// A projected part of an admitted native control. Its shared owner retains
/// both the payload and the original workspace grant.
pub(crate) struct ProjectedNative<T, U>(SharedView<SharedWorkspacePayload<T>, U>);

impl<T, U> Clone for ProjectedNative<T, U> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T, U> std::ops::Deref for ProjectedNative<T, U> {
    type Target = U;
    fn deref(&self) -> &U {
        &self.0
    }
}

impl<T, U> ProjectedNative<T, U> {
    pub(crate) fn owner(&self) -> NativeSharedWorkspace<T> {
        NativeSharedWorkspace(self.0.owner())
    }

    pub(crate) fn try_project<V>(
        &self,
        select: impl for<'a> FnOnce(&'a U) -> Option<&'a V>,
    ) -> Option<ProjectedNative<T, V>> {
        self.0.try_project(select).map(ProjectedNative)
    }
}

impl<T> Clone for NativeSharedWorkspace<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T> std::ops::Deref for NativeSharedWorkspace<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0.value
    }
}

impl<T> NativeSharedWorkspace<T> {
    pub(crate) fn into_projected<U>(
        self,
        select: impl for<'a> FnOnce(&'a T) -> &'a U,
    ) -> ProjectedNative<T, U> {
        ProjectedNative(self.0.into_view(|payload| select(&payload.value)))
    }

    pub(crate) fn get_mut(&mut self) -> Option<&mut T> {
        self.0.get_mut().map(|payload| &mut payload.value)
    }

    pub(crate) fn new_admitted(
        value: T,
        workspace: &WorkspaceCapability,
    ) -> Result<Self, EvalError> {
        let bytes = fallible_shared_layout::<SharedWorkspacePayload<T>>()?;
        let allocation = workspace.charge(bytes)?;
        let payload = Shared::try_new(SharedWorkspacePayload {
            value,
            _allocation: allocation,
        })
        .map_err(|_| EvalError::AllocationFailed {
            construct: "shared execution control",
        })?;
        Ok(Self(payload))
    }
}

#[derive(Debug)]
struct SharedWorkspacePayload<T> {
    value: T,
    // The payload must die before its original grant.
    _allocation: WorkspaceAllocation,
}

impl<T> Clone for SharedWorkspace<T> {
    fn clone(&self) -> Self {
        Self(match &self.0 {
            SharedWorkspaceStorage::Caller(value) => SharedWorkspaceStorage::Caller(value.clone()),
            SharedWorkspaceStorage::Native(value) => SharedWorkspaceStorage::Native(value.clone()),
        })
    }
}

impl<T> SharedWorkspace<T> {
    /// Mutate before publication only while the original control has one owner.
    /// A shared native payload is never cloned to manufacture mutable access.
    pub fn get_mut(&mut self) -> Option<&mut T> {
        match &mut self.0 {
            SharedWorkspaceStorage::Caller(value) => std::sync::Arc::get_mut(value),
            SharedWorkspaceStorage::Native(value) => value.get_mut(),
        }
    }
}

impl<T> std::ops::Deref for SharedWorkspace<T> {
    type Target = T;
    fn deref(&self) -> &T {
        match &self.0 {
            SharedWorkspaceStorage::Caller(value) => value,
            SharedWorkspaceStorage::Native(value) => value,
        }
    }
}

impl<T> AsRef<T> for SharedWorkspace<T> {
    fn as_ref(&self) -> &T {
        self
    }
}

impl<T: PartialEq> PartialEq for SharedWorkspace<T> {
    fn eq(&self, other: &Self) -> bool {
        self.as_ref() == other.as_ref()
    }
}
impl<T: Eq> Eq for SharedWorkspace<T> {}
impl<T: std::hash::Hash> std::hash::Hash for SharedWorkspace<T> {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.as_ref().hash(state);
    }
}

impl<'a, T> IntoIterator for &'a SharedWorkspace<T>
where
    &'a T: IntoIterator,
{
    type Item = <&'a T as IntoIterator>::Item;
    type IntoIter = <&'a T as IntoIterator>::IntoIter;
    fn into_iter(self) -> Self::IntoIter {
        self.as_ref().into_iter()
    }
}

impl<T> From<std::sync::Arc<T>> for SharedWorkspace<T> {
    fn from(value: std::sync::Arc<T>) -> Self {
        Self(SharedWorkspaceStorage::Caller(value))
    }
}

impl<T> SharedWorkspace<T> {
    /// Borrow the payload's original iterator while retaining its shared owner.
    pub fn iter(&self) -> <&T as IntoIterator>::IntoIter
    where
        for<'a> &'a T: IntoIterator,
    {
        self.as_ref().into_iter()
    }
}

impl<T> SharedWorkspace<T> {
    /// Only explicitly caller-owned resident controls may be mutated. A native
    /// shared owner never exposes mutable payload ownership or its admission.
    pub(crate) fn caller_unique_mut(&mut self) -> Option<&mut T> {
        match &mut self.0 {
            SharedWorkspaceStorage::Caller(value) => std::sync::Arc::get_mut(value),
            SharedWorkspaceStorage::Native(_) => None,
        }
    }

    /// Borrow the resident public handle without copying its payload. Native
    /// controls deliberately expose no Arc conversion or unadmitted copy.
    pub(crate) fn caller_arc(&self) -> Option<std::sync::Arc<T>> {
        match &self.0 {
            SharedWorkspaceStorage::Caller(value) => Some(value.clone()),
            SharedWorkspaceStorage::Native(_) => None,
        }
    }

    pub(crate) fn control_bytes() -> usize {
        Shared::<SharedWorkspacePayload<T>>::allocation_layout().size()
    }

    /// Share one native payload with its inseparable allocation owner.
    ///
    /// # Errors
    /// Returns the original layout, allocation or workspace admission refusal.
    pub fn new_admitted(value: T, workspace: &WorkspaceCapability) -> Result<Self, EvalError> {
        NativeSharedWorkspace::new_admitted(value, workspace)
            .map(|payload| Self(SharedWorkspaceStorage::Native(payload)))
    }
}

/// A borrowed native term formatter. Each formatting pass keeps its actual
/// token/container buffers admitted through destruction, without owning a copy
/// of the term or replacing the first physical failure with a formatting error.
pub(crate) struct WorkspaceDebug<'a> {
    value: &'a purrdf_core::TermValue,
    workspace: &'a WorkspaceCapability,
    failure: std::cell::RefCell<Option<EvalError>>,
}
impl<'a> WorkspaceDebug<'a> {
    pub(crate) const fn new(
        value: &'a purrdf_core::TermValue,
        workspace: &'a WorkspaceCapability,
    ) -> Self {
        Self {
            value,
            workspace,
            failure: std::cell::RefCell::new(None),
        }
    }
    pub(crate) fn take_failure(&self) -> Option<EvalError> {
        self.failure.borrow_mut().take()
    }
}
impl core::fmt::Debug for WorkspaceDebug<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let mut frame = LexicalFrame::new(self.workspace);
        let result = self
            .value
            .write_debug_with_memory(f, &mut purrdf_lex::allocation::Memory::new(&mut frame));
        match result {
            Ok(()) => Ok(()),
            Err(purrdf_lex::walk::DebugWriteError::Format(error)) => Err(error),
            Err(purrdf_lex::walk::DebugWriteError::Storage(error)) => {
                let error = frame.storage_error(error, "native term Debug");
                let mut failure = self.failure.borrow_mut();
                if failure.is_none() {
                    *failure = Some(error);
                }
                Err(core::fmt::Error)
            }
        }
    }
}

/// Constructed cell payloads die before their original per-term grants.
/// Borrowing the tuple slice never detaches an engine-owned term or admission.
#[derive(Debug, Default)]
pub(crate) struct ConstructedCells {
    values: Vec<(
        purrdf_core::TermValue,
        purrdf_core::TermValue,
        purrdf_core::TermValue,
    )>,
    grants: Vec<[WorkspaceAllocation; 3]>,
    value_allocation: Option<WorkspaceAllocation>,
    grant_allocation: Option<WorkspaceAllocation>,
}
impl std::ops::Deref for ConstructedCells {
    type Target = [(
        purrdf_core::TermValue,
        purrdf_core::TermValue,
        purrdf_core::TermValue,
    )];
    fn deref(&self) -> &Self::Target {
        &self.values
    }
}
impl ConstructedCells {
    fn reserve(
        &mut self,
        required: usize,
        workspace: &WorkspaceCapability,
    ) -> Result<(), EvalError> {
        if required > self.values.capacity() || required > self.grants.capacity() {
            let current = self.values.capacity().max(self.grants.capacity());
            let capacity = current
                .checked_mul(2)
                .ok_or(EvalError::WorkspaceBoundOverflow)?
                .max(required);
            workspace.reserve_vec(&mut self.values, &mut self.value_allocation, capacity)?;
            workspace.reserve_vec(&mut self.grants, &mut self.grant_allocation, capacity)?;
        }
        Ok(())
    }
    pub(crate) fn push_admitted(
        &mut self,
        cell: (WorkspaceTerm, WorkspaceTerm, WorkspaceTerm),
        workspace: &WorkspaceCapability,
    ) -> Result<(), EvalError> {
        let required = self
            .values
            .len()
            .checked_add(1)
            .ok_or(EvalError::WorkspaceBoundOverflow)?;
        self.reserve(required, workspace)?;
        let (s, sa) = cell.0.into_parts();
        let (p, pa) = cell.1.into_parts();
        let (o, oa) = cell.2.into_parts();
        self.values.push((s, p, o));
        self.grants.push([sa, pa, oa]);
        Ok(())
    }
    pub(crate) fn truncate(&mut self, len: usize) {
        self.values.truncate(len);
        self.grants.truncate(len);
    }
    pub(crate) fn append_admitted(
        &mut self,
        other: &mut Self,
        workspace: &WorkspaceCapability,
    ) -> Result<(), EvalError> {
        let required = self
            .values
            .len()
            .checked_add(other.values.len())
            .ok_or(EvalError::WorkspaceBoundOverflow)?;
        self.reserve(required, workspace)?;
        self.values.append(&mut other.values);
        self.grants.append(&mut other.grants);
        Ok(())
    }
}

/// One original grant for native lexical buffers and controls. Native Memory
/// admits every replacement while old buffers remain alive; the frame stores
/// the first typed evaluator refusal independently of its static leaf marker.
#[derive(Debug)]
pub(crate) struct LexicalFrame {
    workspace: WorkspaceCapability,
    allocation: Option<WorkspaceAllocation>,
    live: usize,
    failure: Option<EvalError>,
}

impl LexicalFrame {
    pub(crate) fn new(workspace: &WorkspaceCapability) -> Self {
        Self {
            workspace: workspace.clone(),
            allocation: None,
            live: 0,
            failure: None,
        }
    }

    /// Adopt the original private query grant without allocating or resizing it.
    /// `allocation` must belong to `workspace` and cover the exact requested
    /// layout total `live_bytes` of the still-live query payload. Native callers
    /// resume Memory with that same total; they never reset a live AST to zero.
    pub(crate) fn from_allocation(
        workspace: &WorkspaceCapability,
        allocation: WorkspaceAllocation,
        live_bytes: usize,
    ) -> Self {
        Self {
            workspace: workspace.clone(),
            allocation: Some(allocation),
            live: live_bytes,
            failure: None,
        }
    }

    pub(crate) const fn admitted_bytes(&self) -> usize {
        self.live
    }
    pub(crate) const fn workspace(&self) -> &WorkspaceCapability {
        &self.workspace
    }
    pub(crate) fn take_failure(&mut self) -> Option<EvalError> {
        self.failure.take()
    }

    /// Preserve a native allocator or layout failure before cleanup can fail.
    pub(crate) fn latch_failure(&mut self, error: EvalError) {
        if self.failure.is_none() {
            self.failure = Some(error);
        }
    }

    pub(crate) fn resize_live(&mut self, live: usize) -> Result<(), EvalError> {
        if self.failure.is_some() {
            return Err(EvalError::WorkspaceStopped);
        }
        let resized: Result<(), EvalError> = (|| {
            let bytes = u64::try_from(live).map_err(|_| EvalError::WorkspaceBoundOverflow)?;
            match &mut self.allocation {
                Some(allocation) => allocation.resize(bytes)?,
                None if live != 0 => self.allocation = Some(self.workspace.charge(bytes)?),
                None => {}
            }
            self.live = live;
            Ok(())
        })();
        if let Err(error) = &resized {
            // These resize failures are fixed-layout/static control errors.
            // The provider's original typed cause remains in QueryWorkspace.
            self.failure = Some(error.clone());
        }
        resized
    }

    pub(crate) fn storage_error(
        &mut self,
        error: purrdf_lex::allocation::StorageError,
        construct: &'static str,
    ) -> EvalError {
        if let purrdf_lex::allocation::StorageError::Capacity(error) = error {
            self.take_failure();
            return EvalError::Capacity(error);
        }
        self.take_failure()
            .unwrap_or_else(|| self.workspace.storage_error(error, construct))
    }

    /// Preserve a native diagnostic's original payload admission at publication.
    /// Refusal leaves its text and original grant enclosed by the caller.
    pub(crate) fn finish_diagnostic(
        &mut self,
        diagnostic: &mut Option<purrdf_core::RdfDiagnostic>,
    ) -> Result<crate::RetainedDiagnostic, EvalError> {
        if let Some(error) = self.take_failure() {
            return Err(error);
        }
        let total = self
            .live
            .checked_add(crate::RetainedDiagnostic::control_bytes())
            .ok_or(EvalError::WorkspaceBoundOverflow)?;
        self.resize_live(total)?;
        let value = diagnostic
            .take()
            .expect("native diagnostic publication owns its payload");
        let allocation = self
            .allocation
            .take()
            .expect("diagnostic control has an original grant");
        self.live = 0;
        crate::RetainedDiagnostic::from_admitted(value, allocation)
    }

    /// Trusted native publications move their buffers without allocating.
    /// Every refusal is selected before the factory materializes the value.
    pub(crate) fn finish_term(
        &mut self,
        factory: impl FnOnce() -> purrdf_core::TermValue,
    ) -> Result<WorkspaceTerm, EvalError> {
        if let Some(error) = self.take_failure() {
            return Err(error);
        }
        if self.allocation.is_none() {
            self.allocation = Some(self.workspace.charge(0)?);
        }
        let allocation = self
            .allocation
            .take()
            .expect("original native grant checked before publication");
        let value = factory();
        Ok(WorkspaceTerm::new(value, allocation))
    }

    /// Publish one originally admitted UTF-8 buffer without copying its bytes.
    /// Construction scratch must already be destroyed, leaving exactly this
    /// buffer in the frame. Refusal leaves the enclosing text and grant intact.
    pub(crate) fn finish_text(
        &mut self,
        text: &mut Option<String>,
    ) -> Result<purrdf_lex::allocation::SharedText, EvalError> {
        use crate::error::{NativeDiagnostic, NativeDiagnosticKind};
        if let Some(error) = self.take_failure() {
            return Err(error);
        }
        let Some(capacity) = text.as_ref().map(String::capacity) else {
            return Err(NativeDiagnostic::error(
                NativeDiagnosticKind::Internal,
                "native text publication has no payload",
                &self.workspace,
            ));
        };
        if capacity != self.live {
            return Err(NativeDiagnostic::error(
                NativeDiagnosticKind::Internal,
                "native text publication retains unmatched working storage",
                &self.workspace,
            ));
        }
        let control =
            purrdf_lex::allocation::SharedText::allocation_layout::<WorkspaceAllocation>().size();
        let bytes = capacity
            .checked_add(control)
            .ok_or(EvalError::WorkspaceBoundOverflow)?;
        self.resize_live(bytes)?;
        // Every fallible admission occurs while both original owners remain
        // enclosing. The native SharedText factory keeps text before its grant
        // even when the actual control allocator refuses.
        let allocation = self
            .allocation
            .take()
            .expect("positive shared control has its original grant");
        let text = text
            .take()
            .expect("native text checked before ownership transfer");
        self.live = 0;
        purrdf_lex::allocation::SharedText::try_from_admitted(text, allocation).map_err(|_| {
            let error = EvalError::AllocationFailed {
                construct: "native text shared control",
            };
            self.failure = Some(error.clone());
            error
        })
    }

    /// Transfer the native surviving layout's original grant with its payload.
    /// No raw public buffer or mutable admitted owner is exposed.
    pub(crate) fn finish_dataset(
        &mut self,
        dataset: &mut Option<purrdf_core::RdfDataset>,
    ) -> Result<purrdf_core::DatasetHandle, EvalError> {
        if let Some(error) = self.take_failure() {
            return Err(error);
        }
        let control = purrdf_core::DatasetHandle::allocation_layout::<WorkspaceAllocation>().size();
        let bytes = self
            .live
            .checked_add(control)
            .ok_or(EvalError::WorkspaceBoundOverflow)?;
        self.resize_live(bytes)?;
        let value = dataset
            .take()
            .expect("native frozen dataset is present before publication");
        let allocation = self
            .allocation
            .take()
            .expect("native dataset control has original admission");
        self.live = 0;
        purrdf_core::DatasetHandle::try_from_admitted(value, allocation).map_err(|_| {
            EvalError::AllocationFailed {
                construct: "native dataset shared control",
            }
        })
    }

    /// Transfer the native surviving layout's original grant with its payload.
    /// No raw public buffer or mutable admitted owner is exposed.
    pub(crate) fn into_allocation(self) -> Option<WorkspaceAllocation> {
        self.allocation
    }
}

impl purrdf_lex::allocation::Admission for LexicalFrame {
    fn resize(&mut self, live: usize) -> Result<(), purrdf_lex::allocation::StorageError> {
        self.resize_live(live)
            .map_err(|_| purrdf_lex::allocation::StorageError::AdmissionFailed)
    }
}

impl purrdf_sparql_algebra::parser::ParserAdmission for LexicalFrame {
    fn text(
        &mut self,
        text: &dyn core::fmt::Display,
    ) -> Result<purrdf_lex::allocation::SharedText, purrdf_lex::allocation::StorageError> {
        if self.failure.is_some() {
            return Err(purrdf_lex::allocation::StorageError::AdmissionFailed);
        }
        self.workspace.authored_text(text).map_err(|error| {
            self.failure = Some(error);
            purrdf_lex::allocation::StorageError::AdmissionFailed
        })
    }
}

trait GrowthAdmission: std::fmt::Debug + Send + Sync {
    fn has_failed(&self) -> bool;
    fn live_limit(&self) -> Option<&Mutex<LiveLimit>> {
        None
    }
    fn live_denial(&self) -> Option<purrdf_core::TrippedGovernor> {
        None
    }
    /// The live bytes a charge may still add without a refusal; `None` without a limit.
    fn live_room(&self) -> Option<u64> {
        None
    }
    fn charge(
        &self,
        bytes: u64,
        capability: &WorkspaceCapability,
    ) -> Result<WorkspaceAllocation, EvalError>;
    fn retain(&self, bytes: u64) -> Result<(), EvalError>;
}

trait AllocationOwner: std::fmt::Debug + Send + Sync {
    fn resize(&mut self, bytes: u64) -> Result<(), EvalError>;
    /// Transfer an existing child grant; this admits no new payload bytes.
    fn transfer_to_publication(&mut self, bytes: u64) -> Result<(), EvalError>;
}

/// Immutable report records retain the actual arrays and each record's native
/// payload grant. Moving records into a receipt never sheds those owners.
#[derive(Debug)]
pub(crate) struct AdmittedRecords<T> {
    values: AdmittedVec<T>,
    // Values and their buffers die before either payload or owner-array grants.
    allocations: AdmittedVec<WorkspaceAllocation>,
}

impl<T> std::ops::Deref for AdmittedRecords<T> {
    type Target = [T];
    fn deref(&self) -> &[T] {
        &self.values
    }
}

impl<T> AdmittedRecords<T> {
    pub(crate) fn with_capacity(
        capacity: usize,
        workspace: &WorkspaceCapability,
    ) -> Result<Self, EvalError> {
        Ok(Self {
            values: AdmittedVec::with_capacity(capacity, workspace)?,
            allocations: if workspace.is_bounded() {
                AdmittedVec::with_capacity(capacity, workspace)?
            } else {
                AdmittedVec::new(workspace)
            },
        })
    }

    pub(crate) fn new(workspace: &WorkspaceCapability) -> Self {
        Self {
            values: AdmittedVec::new(workspace),
            allocations: AdmittedVec::new(workspace),
        }
    }

    pub(crate) fn resident(values: Vec<T>) -> Self {
        let workspace = WorkspaceCapability::resident();
        Self {
            values: AdmittedVec::from_parts(values, None, &workspace),
            allocations: AdmittedVec::new(&workspace),
        }
    }

    pub(crate) fn push(
        &mut self,
        value: T,
        allocation: WorkspaceAllocation,
    ) -> Result<(), EvalError> {
        // The tuple drops its payload before its original grant on either refusal.
        let record = (value, allocation);
        self.values.reserve_next()?;
        if record.1.is_bounded() {
            self.allocations.reserve_next()?;
        }
        let (value, allocation) = record;
        self.values.push_reserved(value);
        if allocation.is_bounded() {
            self.allocations.push_reserved(allocation);
        }
        Ok(())
    }

    pub(crate) fn try_into_resident(self) -> Result<Vec<T>, Self> {
        if self.values.workspace.is_bounded() {
            return Err(self);
        }
        Ok(self.values.into_parts().0)
    }

    pub(crate) fn as_mut_slice(&mut self) -> &mut [T] {
        self.values.as_mut_slice()
    }
}

/// An internal vector whose immutable borrowed view cannot shed its owner.
/// Growth constructs a replacement while the original buffer stays covered,
/// so an allocator failure leaves the original allocation and grant intact.
#[derive(Debug)]
pub struct AdmittedVec<T> {
    values: Vec<T>,
    allocation: Option<WorkspaceAllocation>,
    workspace: WorkspaceCapability,
}

impl<T> std::ops::Deref for AdmittedVec<T> {
    type Target = [T];
    fn deref(&self) -> &Self::Target {
        &self.values
    }
}

impl<T> std::ops::DerefMut for AdmittedVec<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.values
    }
}

impl<T: PartialEq> PartialEq for AdmittedVec<T> {
    fn eq(&self, other: &Self) -> bool {
        self.values == other.values
    }
}
impl<T: Eq> Eq for AdmittedVec<T> {}

impl<'a, T> IntoIterator for &'a AdmittedVec<T> {
    type Item = &'a T;
    type IntoIter = std::slice::Iter<'a, T>;
    fn into_iter(self) -> Self::IntoIter {
        self.values.iter()
    }
}

impl<T> AdmittedVec<T> {
    /// Borrow the original retained array without allocating or detaching its grant.
    #[must_use]
    pub fn as_slice(&self) -> &[T] {
        &self.values
    }

    /// Move iterator values into an array whose replacement storage is admitted
    /// before allocation. Payloads retain their own independent native owners.
    /// # Errors
    /// Returns the original layout, allocation or admission refusal.
    pub fn from_iter_admitted(
        values: impl IntoIterator<Item = T>,
        workspace: &WorkspaceCapability,
    ) -> Result<Self, EvalError> {
        Self::try_from_iter_admitted(values.into_iter().map(Ok), workspace)
    }

    /// Collect fallible payload factories through the original array admission.
    /// # Errors
    /// Returns the first payload, layout, admission or allocator refusal.
    pub fn try_from_iter_admitted<E: From<EvalError>>(
        values: impl IntoIterator<Item = Result<T, E>>,
        workspace: &WorkspaceCapability,
    ) -> Result<Self, E> {
        let values = values.into_iter();
        let mut output = Self::with_capacity(values.size_hint().0, workspace)?;
        for value in values {
            output.push(value?)?;
        }
        Ok(output)
    }
    /// Borrow the authority retained by this array, including an empty array.
    #[must_use]
    pub fn workspace(&self) -> &WorkspaceCapability {
        &self.workspace
    }
    /// A known array layout, admitted before its fallible allocation.
    /// # Errors
    /// Returns layout overflow, admission refusal or allocator failure.
    pub fn with_capacity(
        capacity: usize,
        workspace: &WorkspaceCapability,
    ) -> Result<Self, EvalError> {
        let layout = std::alloc::Layout::array::<T>(capacity)
            .map_err(|_| EvalError::WorkspaceBoundOverflow)?;
        let allocation = if layout.size() == 0 {
            None
        } else {
            Some(workspace.charge(
                u64::try_from(layout.size()).map_err(|_| EvalError::WorkspaceBoundOverflow)?,
            )?)
        };
        let values = vector::<T>(capacity, "admitted vector")?;
        Ok(Self {
            values,
            allocation,
            workspace: workspace.clone(),
        })
    }

    /// Mutating existing elements cannot grow or detach the covered buffer.
    pub fn as_mut_slice(&mut self) -> &mut [T] {
        &mut self.values
    }

    /// Empty native storage sharing its execution's growth capability.
    #[must_use]
    pub fn new(workspace: &WorkspaceCapability) -> Self {
        Self {
            values: Vec::new(),
            allocation: None,
            workspace: workspace.clone(),
        }
    }

    /// Transfer a buffer and its existing admission together after an in-place
    /// representation change. Callers must retain the original allocation grant.
    pub(crate) fn from_parts(
        values: Vec<T>,
        allocation: Option<WorkspaceAllocation>,
        workspace: &WorkspaceCapability,
    ) -> Self {
        Self {
            values,
            allocation,
            workspace: workspace.clone(),
        }
    }

    pub(crate) fn into_parts(self) -> (Vec<T>, Option<WorkspaceAllocation>) {
        (self.values, self.allocation)
    }

    /// Move resident storage without copying its elements. A bounded vector
    /// returns its complete unchanged owner rather than shedding admission.
    ///
    /// # Errors
    /// Returns the original admitted owner for a bounded execution.
    pub fn try_into_resident(self) -> Result<Vec<T>, Self> {
        if self.workspace.is_bounded() {
            return Err(self);
        }
        Ok(self.values)
    }

    /// The number of values the admitted array holds without growing.
    pub(crate) fn capacity(&self) -> usize {
        self.values.capacity()
    }

    /// Retain a subset in place without growing or detaching the original array.
    pub(crate) fn retain(&mut self, keep: impl FnMut(&T) -> bool) {
        self.values.retain(keep);
    }

    /// Drop all values while retaining the existing metadata buffer admission.
    pub fn clear(&mut self) {
        self.values.clear();
    }
    /// Drop values after a prefix, retaining the existing buffer admission.
    pub fn truncate(&mut self, length: usize) {
        self.values.truncate(length);
    }
    /// Remove adjacent equal values without replacing the admitted buffer.
    pub(crate) fn dedup(&mut self)
    where
        T: PartialEq,
    {
        self.values.dedup();
    }

    /// Move the last element while retaining its vector metadata admission.
    pub fn pop(&mut self) -> Option<T> {
        self.values.pop()
    }

    /// Remove one ordered element while keeping the original array admitted.
    pub(crate) fn remove(&mut self, index: usize) -> T {
        self.values.remove(index)
    }

    /// Drain a suffix while borrowing the original admitted metadata owner.
    pub fn drain_from(&mut self, start: usize) -> std::vec::Drain<'_, T> {
        self.values.drain(start..)
    }

    /// Append after admitting and fallibly allocating replacement capacity.
    ///
    /// # Errors
    /// Returns layout overflow, admission refusal or allocator failure.
    pub fn push(&mut self, value: T) -> Result<(), EvalError> {
        self.reserve_next()?;
        self.values.push(value);
        Ok(())
    }

    pub(crate) fn try_extend(
        &mut self,
        values: impl IntoIterator<Item = T>,
    ) -> Result<(), EvalError> {
        for value in values {
            self.push(value)?;
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn from_resident(values: Vec<T>) -> Self {
        Self {
            values,
            allocation: None,
            workspace: WorkspaceCapability::resident(),
        }
    }

    pub(crate) fn reserve_additional(&mut self, additional: usize) -> Result<(), EvalError> {
        self.workspace
            .reserve_vec_for_append(&mut self.values, &mut self.allocation, additional)
    }

    /// Transfer owners after their destination capacity has already been admitted.
    /// The source metadata owner stays attached to its now-empty original buffer.
    pub(crate) fn append_reserved(&mut self, other: &mut Self) {
        assert!(self.values.capacity() - self.values.len() >= other.values.len());
        self.values.append(&mut other.values);
    }

    pub(crate) fn reserve_next(&mut self) -> Result<(), EvalError> {
        self.reserve_additional(1)
    }

    /// Admit exactly `required` slots in total; a no-op when they already exist.
    pub(crate) fn reserve_total(&mut self, required: usize) -> Result<(), EvalError> {
        self.workspace
            .reserve_vec(&mut self.values, &mut self.allocation, required)
    }

    pub(crate) fn push_reserved(&mut self, value: T) {
        assert!(
            self.values.len() < self.values.capacity(),
            "native destination reserved before ownership transfer"
        );
        self.values.push(value);
    }
}

/// A fixed-key native table retaining its actual hashbrown array admission.
/// Returned references borrow the table; replacement moves each entry once.
#[derive(Debug)]
pub struct AdmittedMap<K, V> {
    entries: purrdf_core::hash::table::HashTable<(K, V)>,
    allocation: Option<WorkspaceAllocation>,
}

impl<K, V> Default for AdmittedMap<K, V> {
    fn default() -> Self {
        Self {
            entries: purrdf_core::hash::table::HashTable::new(),
            allocation: None,
        }
    }
}

impl<K, V> AdmittedMap<K, V> {
    pub(crate) fn into_parts(
        self,
    ) -> (
        purrdf_core::hash::table::HashTable<(K, V)>,
        Option<WorkspaceAllocation>,
    ) {
        (self.entries, self.allocation)
    }
}

impl<K: Eq + std::hash::Hash, V> AdmittedMap<K, V> {
    /// Destroy entries while retaining the admitted reusable table buffer.
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// Borrow an entry under the table's existing hash and equality law.
    pub(crate) fn get_with_hash(&self, hash: u64, matches: impl FnMut(&K) -> bool) -> Option<&V> {
        let mut matches = matches;
        self.entries
            .find(hash, |(key, _)| matches(key))
            .map(|(_, value)| value)
    }

    /// The live entry count; retained spare capacity remains admitted.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn capacity(&self) -> usize {
        self.entries.capacity()
    }

    /// Whether there are no live entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Borrow membership without cloning a key or allocating a table.
    #[must_use]
    pub fn contains_key<Q: ?Sized + Eq + std::hash::Hash>(&self, key: &Q) -> bool
    where
        K: std::borrow::Borrow<Q>,
    {
        self.get(key).is_some()
    }

    /// Borrow payloads without a copied iterator buffer.
    pub fn values(&self) -> impl Iterator<Item = &V> {
        self.iter().map(|(_, value)| value)
    }

    #[cfg(test)]
    pub(crate) fn insert(&mut self, key: K, value: V) -> Option<V> {
        self.insert_admitted(key, value, &WorkspaceCapability::resident())
            .expect("resident table allocation failed")
    }

    /// Borrow each existing key and value without an iterator allocation.
    pub fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        self.entries.iter().map(|entry| (&entry.0, &entry.1))
    }

    /// Borrow existing keys and mutable values without growing the table.
    pub fn iter_mut(&mut self) -> impl Iterator<Item = (&K, &mut V)> {
        self.entries
            .iter_mut()
            .map(|entry| (&entry.0, &mut entry.1))
    }

    /// Borrow a value using the same fixed hash and a borrowed key identity.
    #[must_use]
    pub fn get<Q: ?Sized + Eq + std::hash::Hash>(&self, key: &Q) -> Option<&V>
    where
        K: std::borrow::Borrow<Q>,
    {
        self.get_key_value(key).map(|(_, value)| value)
    }

    /// Borrow the original key and value without copying either owner.
    #[must_use]
    pub fn get_key_value<Q: ?Sized + Eq + std::hash::Hash>(&self, key: &Q) -> Option<(&K, &V)>
    where
        K: std::borrow::Borrow<Q>,
    {
        self.entries
            .find(purrdf_hash::fixed::hash_one(key), |entry| {
                <K as std::borrow::Borrow<Q>>::borrow(&entry.0) == key
            })
            .map(|entry| (&entry.0, &entry.1))
    }

    /// Mutate a value while its original table and payload owners remain alive.
    #[must_use]
    pub fn get_mut<Q: ?Sized + Eq + std::hash::Hash>(&mut self, key: &Q) -> Option<&mut V>
    where
        K: std::borrow::Borrow<Q>,
    {
        self.entries
            .find_mut(purrdf_hash::fixed::hash_one(key), |entry| {
                <K as std::borrow::Borrow<Q>>::borrow(&entry.0) == key
            })
            .map(|entry| &mut entry.1)
    }

    /// Move a value out without allocating or releasing the live table buffer.
    pub fn remove<Q: ?Sized + Eq + std::hash::Hash>(&mut self, key: &Q) -> Option<V>
    where
        K: std::borrow::Borrow<Q>,
    {
        let entry = self
            .entries
            .find_entry(purrdf_hash::fixed::hash_one(key), |entry| {
                <K as std::borrow::Borrow<Q>>::borrow(&entry.0) == key
            })
            .ok()?;
        Some(entry.remove().0.1)
    }

    /// Insert or replace after admitting any concrete replacement table.
    /// # Errors
    /// Returns layout overflow, admission refusal or allocator failure.
    pub fn insert_admitted(
        &mut self,
        key: K,
        value: V,
        workspace: &WorkspaceCapability,
    ) -> Result<Option<V>, EvalError> {
        let hash = purrdf_hash::fixed::hash_one(&key);
        if let Some(entry) = self.entries.find_mut(hash, |entry| entry.0 == key) {
            return Ok(Some(std::mem::replace(&mut entry.1, value)));
        }
        let needed = self
            .entries
            .len()
            .checked_add(1)
            .ok_or(EvalError::WorkspaceBoundOverflow)?;
        if needed > self.entries.capacity() {
            let capacity = self
                .entries
                .capacity()
                .checked_mul(2)
                .ok_or(EvalError::WorkspaceBoundOverflow)?
                .max(needed);
            let bytes = purrdf_core::hash::hash_table_allocation_bound::<(K, V)>(capacity)
                .ok_or(EvalError::WorkspaceBoundOverflow)?;
            let allocation = workspace
                .charge(u64::try_from(bytes).map_err(|_| EvalError::WorkspaceBoundOverflow)?)?;
            let mut entries = purrdf_core::hash::table::HashTable::new();
            entries
                .try_reserve(capacity, |entry: &(K, V)| {
                    purrdf_hash::fixed::hash_one(&entry.0)
                })
                .map_err(|_| EvalError::AllocationFailed {
                    construct: "admitted native table",
                })?;
            // Draining moves payloads and does not allocate a temporary buffer.
            // The old table stays admitted until assignment destroys its array.
            for entry in self.entries.drain() {
                entries.insert_unique(purrdf_hash::fixed::hash_one(&entry.0), entry, |entry| {
                    purrdf_hash::fixed::hash_one(&entry.0)
                });
            }
            self.entries = entries;
            self.allocation = Some(allocation);
        }
        self.entries.insert_unique(hash, (key, value), |entry| {
            purrdf_hash::fixed::hash_one(&entry.0)
        });
        Ok(None)
    }
}

/// A native binary heap whose capacity and sorted output retain admission.
/// Growth reserves a replacement before moving the original heap buffer.
#[derive(Debug)]
pub struct AdmittedHeap<T: Ord> {
    values: std::collections::BinaryHeap<T>,
    allocation: Option<WorkspaceAllocation>,
    workspace: WorkspaceCapability,
}

impl<T: Ord> AdmittedHeap<T> {
    /// An empty heap associated with this execution.
    #[must_use]
    pub fn new(workspace: &WorkspaceCapability) -> Self {
        Self {
            values: std::collections::BinaryHeap::new(),
            allocation: None,
            workspace: workspace.clone(),
        }
    }

    /// A concrete element array admitted before allocation.
    /// # Errors
    /// Returns layout overflow, admission refusal or allocator failure.
    pub fn with_capacity(
        capacity: usize,
        workspace: &WorkspaceCapability,
    ) -> Result<Self, EvalError> {
        let (values, allocation) =
            AdmittedVec::<T>::with_capacity(capacity, workspace)?.into_parts();
        Ok(Self {
            values: std::collections::BinaryHeap::from(values),
            allocation,
            workspace: workspace.clone(),
        })
    }

    /// Append after fallibly acquiring any required replacement buffer.
    /// # Errors
    /// Returns layout overflow, admission refusal or allocator failure.
    pub fn push(&mut self, value: T) -> Result<(), EvalError> {
        if self.values.len() == self.values.capacity() {
            let needed = self
                .values
                .len()
                .checked_add(1)
                .ok_or(EvalError::WorkspaceBoundOverflow)?;
            let capacity = self
                .values
                .capacity()
                .checked_mul(2)
                .ok_or(EvalError::WorkspaceBoundOverflow)?
                .max(needed);
            let replacement = AdmittedVec::<T>::with_capacity(capacity, &self.workspace)?;
            let (mut values, allocation) = replacement.into_parts();
            // Both old and replacement arrays remain admitted during transfer.
            // These operations move elements; none clones an element payload.
            let mut old = std::mem::take(&mut self.values).into_vec();
            values.append(&mut old);
            self.values = std::collections::BinaryHeap::from(values);
            drop(old);
            self.allocation = allocation;
        }
        self.values.push(value);
        Ok(())
    }

    /// Remove the greatest item without growing or detaching storage.
    pub fn pop(&mut self) -> Option<T> {
        self.values.pop()
    }

    /// Borrow the greatest item.
    #[must_use]
    pub fn peek(&self) -> Option<&T> {
        self.values.peek()
    }

    /// The number of retained items.
    #[must_use]
    pub fn len(&self) -> usize {
        self.values.len()
    }

    /// Whether the heap contains no items.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    /// Sort in place and transfer the same array together with its grant.
    #[must_use]
    pub fn into_sorted_vec(self) -> AdmittedVec<T> {
        AdmittedVec::from_parts(
            self.values.into_sorted_vec(),
            self.allocation,
            &self.workspace,
        )
    }
}

/// A consuming iterator retaining its original metadata buffer admission.
#[derive(Debug)]
pub struct AdmittedVecIntoIter<T> {
    values: std::vec::IntoIter<T>,
    _allocation: Option<WorkspaceAllocation>,
}
impl<T> AdmittedVecIntoIter<T> {
    /// Borrow the unconsumed elements without advancing the iterator or its grant.
    #[must_use]
    pub fn as_slice(&self) -> &[T] {
        self.values.as_slice()
    }
}

impl<T> Iterator for AdmittedVecIntoIter<T> {
    type Item = T;
    fn next(&mut self) -> Option<T> {
        self.values.next()
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.values.size_hint()
    }
}
impl<T> ExactSizeIterator for AdmittedVecIntoIter<T> {}
impl<T> IntoIterator for AdmittedVec<T> {
    type Item = T;
    type IntoIter = AdmittedVecIntoIter<T>;
    fn into_iter(self) -> Self::IntoIter {
        AdmittedVecIntoIter {
            values: self.values.into_iter(),
            _allocation: self.allocation,
        }
    }
}

impl<E: Clone + std::error::Error + Send + Sync + 'static> AllocationOwner
    for [WorkspaceCharge<E>; 1]
{
    fn resize(&mut self, bytes: u64) -> Result<(), EvalError> {
        self[0].resize(bytes)
    }
    fn transfer_to_publication(&mut self, bytes: u64) -> Result<(), EvalError> {
        self[0].transfer_to_publication(bytes)
    }
}

/// Shared execution admission lent to native producers and nested evaluation.
/// Each granted owner retains the original typed account without changing its
/// error type or promoting a borrowed provider to a static lifetime.
#[derive(Debug, Clone, Default)]
pub struct WorkspaceCapability {
    owner: Option<Shared<Box<dyn GrowthAdmission>>>,
}

/// A validated native IRI retaining its original lexical allocation admission.
#[derive(Debug)]
pub struct WorkspaceIri {
    value: purrdf_core::Iri,
    _frame: LexicalFrame,
}
impl std::ops::Deref for WorkspaceIri {
    type Target = purrdf_core::Iri;
    fn deref(&self) -> &Self::Target {
        &self.value
    }
}
impl PartialEq for WorkspaceIri {
    fn eq(&self, other: &Self) -> bool {
        self.value == other.value
    }
}
impl Eq for WorkspaceIri {}

/// A copied exact integer retaining its original native allocation admission.
#[derive(Debug)]
pub struct WorkspaceInteger {
    value: purrdf_xsd::exact::Integer,
    _frame: LexicalFrame,
}
impl std::ops::Deref for WorkspaceInteger {
    type Target = purrdf_xsd::exact::Integer;
    fn deref(&self) -> &Self::Target {
        &self.value
    }
}
impl thin_rust_error::StructuredError for WorkspaceInteger {
    thin_rust_error::error_visit! {
        @record self { value, _frame } => "workspace-integer" {
            "value" => Record(&self.value),
        }
    }
}

/// Validated IRI retaining either caller configuration or its original native grant.
#[derive(Clone)]
pub struct OwnedIri(OwnedIriStorage);
#[derive(Clone)]
enum OwnedIriStorage {
    Caller(purrdf_core::Iri),
    Native(SharedWorkspace<WorkspaceIri>),
}
impl OwnedIri {
    /// Move caller-owned validated configuration without another allocation.
    #[must_use]
    pub const fn caller(value: purrdf_core::Iri) -> Self {
        Self(OwnedIriStorage::Caller(value))
    }
    /// Borrow the validated value without detaching its native owner.
    #[must_use]
    pub fn as_iri(&self) -> &purrdf_core::Iri {
        match &self.0 {
            OwnedIriStorage::Caller(value) => value,
            OwnedIriStorage::Native(value) => value,
        }
    }
    /// Admit the first caller-to-native copy; native clones share its original grant.
    /// # Errors
    /// Returns original layout, admission or allocator refusal before publication.
    pub fn clone_admitted(&self, workspace: &WorkspaceCapability) -> Result<Self, EvalError> {
        match &self.0 {
            OwnedIriStorage::Native(value) => Ok(Self(OwnedIriStorage::Native(value.clone()))),
            OwnedIriStorage::Caller(value) => workspace
                .clone_iri(value)
                .map(|value| Self(OwnedIriStorage::Native(value))),
        }
    }
}
impl PartialEq for OwnedIri {
    fn eq(&self, other: &Self) -> bool {
        self.as_iri().as_str() == other.as_iri().as_str()
    }
}
impl Eq for OwnedIri {}
impl PartialOrd for OwnedIri {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for OwnedIri {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.as_iri().as_str().cmp(other.as_iri().as_str())
    }
}
impl std::hash::Hash for OwnedIri {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::hash::Hash::hash(self.as_iri().as_str(), state);
    }
}
impl std::fmt::Debug for OwnedIri {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self.as_iri(), f)
    }
}

impl WorkspaceCapability {
    /// Copy an exact integer through its native storage home, retaining its grant.
    /// # Errors
    /// Returns the original native layout, admission or allocator refusal.
    pub fn copy_integer(
        &self,
        value: &purrdf_xsd::exact::Integer,
    ) -> Result<WorkspaceInteger, EvalError> {
        let mut frame = LexicalFrame::new(self);
        let result = value.copy_with_memory(&mut purrdf_lex::allocation::Memory::new(&mut frame));
        let value = result.map_err(|error| frame.storage_error(error, "native exact integer"))?;
        Ok(WorkspaceInteger {
            value,
            _frame: frame,
        })
    }

    /// Parse one new IRI through the original lexical home before publication.
    /// # Errors
    /// Returns the original physical refusal or an admitted grammar diagnostic.
    pub fn parse_iri(&self, text: &str) -> Result<OwnedIri, EvalError> {
        let mut frame = LexicalFrame::new(self);
        let parsed = purrdf_iri::parse_with_memory(
            text,
            &mut purrdf_lex::allocation::Memory::new(&mut frame),
        );
        let value = match parsed {
            Ok(value) => value,
            Err(purrdf_iri::IriReadError::Storage(error)) => {
                return Err(frame.storage_error(error, "native IRI recognition"));
            }
            Err(purrdf_iri::IriReadError::Lexical(error)) => {
                return Err(crate::NativeDiagnostic::error(
                    crate::NativeDiagnosticKind::Data,
                    format_args!("invalid IRI <{text}>: {error}"),
                    self,
                ));
            }
        };
        SharedWorkspace::new_admitted(
            WorkspaceIri {
                value,
                _frame: frame,
            },
            self,
        )
        .map(|value| OwnedIri(OwnedIriStorage::Native(value)))
    }

    /// Copy one validated IRI through its single lexical home and retain both
    /// the payload and its admitted shared control through final destruction.
    /// # Errors
    /// Returns the original native layout, admission or allocator refusal.
    pub fn clone_iri(
        &self,
        value: &purrdf_core::Iri,
    ) -> Result<SharedWorkspace<WorkspaceIri>, EvalError> {
        let mut frame = LexicalFrame::new(self);
        let result = value.clone_with_memory(&mut purrdf_lex::allocation::Memory::new(&mut frame));
        let value = result.map_err(|error| frame.storage_error(error, "native IRI lexical"))?;
        SharedWorkspace::new_admitted(
            WorkspaceIri {
                value,
                _frame: frame,
            },
            self,
        )
    }
}

/// Admission for one allocation owner. Declare it after the payload it covers so
/// the payload dies before the capacity is released. It deliberately cannot be
/// cloned independently of that payload.
#[derive(Debug)]
pub struct WorkspaceAllocation {
    owner: Option<Box<dyn AllocationOwner>>,
}

/// A copied native term that keeps its allocation admitted while borrowed.
#[derive(Debug)]
pub struct WorkspaceTerm {
    value: purrdf_core::TermValue,
    layout: Option<crate::retained::TermLayout>,
    allocation: WorkspaceAllocation,
}
impl std::ops::Deref for WorkspaceTerm {
    type Target = purrdf_core::TermValue;
    fn deref(&self) -> &Self::Target {
        &self.value
    }
}
impl std::borrow::Borrow<purrdf_core::TermValue> for WorkspaceTerm {
    fn borrow(&self) -> &purrdf_core::TermValue {
        &self.value
    }
}
impl WorkspaceTerm {
    pub(crate) const fn has_admission(&self) -> bool {
        self.allocation.is_bounded()
    }

    pub(crate) const fn resident(value: purrdf_core::TermValue) -> Self {
        Self::new(value, WorkspaceAllocation { owner: None })
    }
    /// Enclose a native term built under the supplied pre-acquired admission.
    /// Producers must acquire that admission before constructing the payload.
    #[must_use]
    pub const fn new(value: purrdf_core::TermValue, allocation: WorkspaceAllocation) -> Self {
        Self {
            value,
            layout: None,
            allocation,
        }
    }
    pub(crate) const fn with_layout(
        value: purrdf_core::TermValue,
        allocation: WorkspaceAllocation,
        layout: crate::retained::TermLayout,
    ) -> Self {
        Self {
            value,
            layout: Some(layout),
            allocation,
        }
    }

    pub(crate) fn layout(
        &self,
        workspace: &WorkspaceCapability,
    ) -> Result<crate::retained::TermLayout, EvalError> {
        self.layout
            .map_or_else(|| crate::retained::term_layout(&self.value, workspace), Ok)
    }
    pub(crate) fn into_parts(self) -> (purrdf_core::TermValue, WorkspaceAllocation) {
        (self.value, self.allocation)
    }
    /// Move the actual payload grant into the original query publication owner.
    /// The enclosing value stays admitted through every fallible step; only its
    /// now-unused per-value control is released when this carrier is destroyed.
    pub(crate) fn retain_for_publication(
        mut self,
        workspace: &WorkspaceCapability,
    ) -> Result<purrdf_core::TermValue, EvalError> {
        let bytes = self.layout(workspace)?.bytes;
        self.allocation.transfer_to_publication(bytes)?;
        Ok(self.value)
    }
    /// Move a resident term out while refusing to detach any native admission.
    ///
    /// # Errors
    /// Returns the original owner unchanged when its allocation is bounded.
    pub fn into_resident(self) -> Result<purrdf_core::TermValue, Self> {
        if self.allocation.is_bounded() {
            Err(self)
        } else {
            Ok(self.value)
        }
    }

    /// Assemble already admitted components without duplicating their payloads.
    /// All native boxes are acquired before the original component owners drop.
    pub(crate) fn triple(
        s: Self,
        p: Self,
        o: Self,
        workspace: &WorkspaceCapability,
    ) -> Result<Self, EvalError> {
        let mut bytes = 0u64;
        let mut nodes = 1usize;
        for value in [&s, &p, &o] {
            let layout = value.layout(workspace)?;
            bytes = bytes
                .checked_add(layout.bytes)
                .ok_or(EvalError::WorkspaceBoundOverflow)?;
            nodes = nodes
                .checked_add(layout.nodes)
                .ok_or(EvalError::WorkspaceBoundOverflow)?;
        }
        let boxes = std::alloc::Layout::array::<purrdf_core::TermValue>(3)
            .map_err(|_| EvalError::WorkspaceBoundOverflow)?
            .size();
        bytes = bytes
            .checked_add(u64::try_from(boxes).map_err(|_| EvalError::WorkspaceBoundOverflow)?)
            .ok_or(EvalError::WorkspaceBoundOverflow)?;
        struct Components {
            s: Option<purrdf_core::TermValue>,
            p: Option<purrdf_core::TermValue>,
            o: Option<purrdf_core::TermValue>,
            _s_owner: WorkspaceAllocation,
            _p_owner: WorkspaceAllocation,
            admission: WorkspaceAllocation,
        }
        let (s, s_owner) = s.into_parts();
        let (p, p_owner) = p.into_parts();
        let (o, admission) = o.into_parts();
        let mut components = Components {
            s: Some(s),
            p: Some(p),
            o: Some(o),
            _s_owner: s_owner,
            _p_owner: p_owner,
            admission,
        };
        components.admission.resize(bytes)?;
        let s = purrdf_core::small::try_boxed(components.s.take().expect("owned subject"))
            .map_err(|_| EvalError::AllocationFailed {
                construct: "TRIPLE subject box",
            })?;
        let p = purrdf_core::small::try_boxed(components.p.take().expect("owned predicate"))
            .map_err(|_| EvalError::AllocationFailed {
                construct: "TRIPLE predicate box",
            })?;
        let o = purrdf_core::small::try_boxed(components.o.take().expect("owned object")).map_err(
            |_| EvalError::AllocationFailed {
                construct: "TRIPLE object box",
            },
        )?;
        let value = purrdf_core::TermValue::Triple {
            s: s.into(),
            p: p.into(),
            o: o.into(),
        };
        let value = Self::with_layout(
            value,
            components.admission,
            crate::retained::TermLayout { bytes, nodes },
        );
        Ok(value)
    }
}

impl WorkspaceAllocation {
    fn transfer_to_publication(&mut self, bytes: u64) -> Result<(), EvalError> {
        self.owner
            .as_mut()
            .map_or(Ok(()), |owner| owner.transfer_to_publication(bytes))
    }
    /// Whether a live operational account owns this allocation grant.
    #[must_use]
    pub const fn is_bounded(&self) -> bool {
        self.owner.is_some()
    }
    /// Admit a replacement capacity before growth, or settle a temporary peak
    /// to the actual surviving payload. A refused resize preserves the previous
    /// charge and the account's first typed operational failure.
    ///
    /// # Errors
    /// Returns checked-layout overflow or the original admission refusal.
    pub fn resize(&mut self, bytes: u64) -> Result<(), EvalError> {
        self.owner
            .as_mut()
            .map_or(Ok(()), |owner| owner.resize(bytes))
    }
}

impl WorkspaceCapability {
    /// Construct one owned term through the original native lexical memory.
    /// The producer releases construction scratch before returning its payload.
    ///
    /// # Errors
    /// Preserves the original producer, admission, layout or allocator failure.
    pub fn authored_term_with(
        &self,
        produce: impl FnOnce(
            &mut purrdf_lex::allocation::Memory<'_, dyn purrdf_lex::allocation::Admission>,
        ) -> Result<purrdf_core::TermValue, EvalError>,
    ) -> Result<WorkspaceTerm, EvalError> {
        let mut frame = LexicalFrame::new(self);
        let produced = produce(&mut purrdf_lex::allocation::Memory::new(
            &mut frame as &mut dyn purrdf_lex::allocation::Admission,
        ));
        let value = match produced {
            Ok(value) => value,
            Err(error) => {
                return Err(match error {
                    EvalError::WorkspaceStopped => frame.take_failure().unwrap_or(error),
                    // A failed physical operation can precede a failed refund.
                    // Preserve that operation's original typed cause.
                    _ => error,
                });
            }
        };
        frame.finish_term(|| value)
    }

    /// Adapt a lexical storage marker without allocating a diagnostic payload.
    /// The enclosing native frame retains any original admission failure.
    #[must_use]
    pub fn storage_error(
        &self,
        error: purrdf_lex::allocation::StorageError,
        construct: &'static str,
    ) -> EvalError {
        match error {
            purrdf_lex::allocation::StorageError::Capacity(error) => EvalError::Capacity(error),
            purrdf_lex::allocation::StorageError::SizeOverflow => EvalError::WorkspaceBoundOverflow,
            purrdf_lex::allocation::StorageError::AllocationFailed => {
                EvalError::AllocationFailed { construct }
            }
            purrdf_lex::allocation::StorageError::AdmissionFailed => EvalError::WorkspaceStopped,
            purrdf_lex::allocation::StorageError::FormattingFailed => {
                EvalError::UnstableNativeDiagnostic
            }
        }
    }

    /// Publish text constructed through the original native lexical memory.
    ///
    /// The producer releases construction scratch and returns the one surviving
    /// string. Publication moves that exact buffer into its shared owner; an
    /// original admission refusal outranks the producer's static storage marker.
    ///
    /// # Errors
    /// Returns the original producer, storage, admission or allocator failure.
    pub fn authored_text_with(
        &self,
        produce: impl FnOnce(
            &mut purrdf_lex::allocation::Memory<'_, dyn purrdf_lex::allocation::Admission>,
        ) -> Result<String, EvalError>,
    ) -> Result<purrdf_lex::allocation::SharedText, EvalError> {
        let mut frame = LexicalFrame::new(self);
        let produced = produce(&mut purrdf_lex::allocation::Memory::new(
            &mut frame as &mut dyn purrdf_lex::allocation::Admission,
        ));
        let text = match produced {
            Ok(text) => text,
            Err(error) => return Err(frame.take_failure().unwrap_or(error)),
        };
        frame.finish_text(&mut Some(text))
    }

    /// Publish native-authored algebra text with its original immutable owner.
    pub fn authored_text(
        &self,
        value: &(impl std::fmt::Display + ?Sized),
    ) -> Result<purrdf_lex::allocation::SharedText, EvalError> {
        let length = display_len(value)?;
        let control =
            purrdf_lex::allocation::SharedText::allocation_layout::<WorkspaceAllocation>().size();
        let bytes = length
            .checked_add(control)
            .ok_or(EvalError::WorkspaceBoundOverflow)?;
        let admission =
            self.charge(u64::try_from(bytes).map_err(|_| EvalError::WorkspaceBoundOverflow)?)?;
        let text = format_exact(value, length, "authored algebra text")?;
        purrdf_lex::allocation::SharedText::try_from_admitted(text, admission).map_err(|_| {
            EvalError::AllocationFailed {
                construct: "authored algebra text owner",
            }
        })
    }

    /// Compute the fixed RDF identity hash under its native traversal admission.
    ///
    /// # Errors
    /// Returns layout overflow, admission refusal or native allocation failure.
    pub fn term_hash(&self, value: &purrdf_core::TermValue) -> Result<u64, EvalError> {
        use std::hash::Hasher;
        let nodes = crate::retained::term_layout(value, self)?.nodes;
        let bytes = purrdf_core::TermValue::hash_workspace_bound(nodes)
            .ok_or(EvalError::WorkspaceBoundOverflow)?;
        let _working =
            self.charge(u64::try_from(bytes).map_err(|_| EvalError::WorkspaceBoundOverflow)?)?;
        let mut hasher = purrdf_hash::fixed::FixedHasher::default();
        value
            .try_hash(&mut hasher)
            .map_err(|_| EvalError::AllocationFailed {
                construct: "native term hash",
            })?;
        Ok(hasher.finish())
    }
    /// Copy one borrowed IRI through the actual single lexical term factory.
    /// # Errors
    /// Returns checked layout, before-copy admission or allocator refusal.
    pub fn iri(&self, iri: &str) -> Result<WorkspaceTerm, EvalError> {
        self.lexical_term(iri, "IRI lookup key", purrdf_core::TermValue::Iri)
    }
    /// Copy one borrowed blank spelling while preserving its RDF document scope.
    /// # Errors
    /// Returns checked layout, before-copy admission or allocator refusal.
    pub fn blank(
        &self,
        label: &str,
        scope: purrdf_core::BlankScope,
    ) -> Result<WorkspaceTerm, EvalError> {
        self.lexical_term(label, "blank spelling", |label| {
            purrdf_core::TermValue::Blank { label, scope }
        })
    }
    fn lexical_term(
        &self,
        text: &str,
        construct: &'static str,
        make: impl FnOnce(String) -> purrdf_core::TermValue,
    ) -> Result<WorkspaceTerm, EvalError> {
        let bytes = u64::try_from(text.len()).map_err(|_| EvalError::WorkspaceBoundOverflow)?;
        let allocation = self.charge(bytes)?;
        let lexical = string(text, construct)?;
        Ok(WorkspaceTerm::with_layout(
            make(lexical),
            allocation,
            crate::retained::TermLayout { bytes, nodes: 1 },
        ))
    }

    /// Whether allocations admitted by this capability retain an operational account.
    #[must_use]
    pub const fn is_bounded(&self) -> bool {
        self.owner.is_some()
    }

    /// Construct a literal from stable borrowed formatting under one payload grant.
    /// This calls the existing term constructor with owned strings, avoiding
    /// a rendered temporary followed by a second lexical copy.
    /// # Errors
    /// Returns typed checked-layout, admission, allocation or formatting failure.
    pub fn literal(
        &self,
        lexical: impl core::fmt::Display,
        datatype: &str,
    ) -> Result<WorkspaceTerm, EvalError> {
        let length = display_len(&lexical)?;
        let bytes = length
            .checked_add(datatype.len())
            .ok_or(EvalError::WorkspaceBoundOverflow)?;
        let allocation =
            self.charge(u64::try_from(bytes).map_err(|_| EvalError::WorkspaceBoundOverflow)?)?;
        let lexical = format_exact(&lexical, length, "native literal lexical text")?;
        let datatype = string(datatype, "native literal datatype")?;
        Ok(WorkspaceTerm::new(
            purrdf_core::TermValue::typed_literal(lexical, datatype),
            allocation,
        ))
    }
    /// An allocation-free capability for resident execution.
    #[must_use]
    pub const fn resident() -> Self {
        Self { owner: None }
    }

    /// Compare RDF identity while admitting the native comparison work-list.
    ///
    /// # Errors
    /// Returns physical overflow, admission refusal or native allocator refusal.
    pub fn terms_equal(
        &self,
        left: &purrdf_core::TermValue,
        right: &purrdf_core::TermValue,
    ) -> Result<bool, EvalError> {
        self.terms_cmp_inner(left, right, true)
            .map(|order| order == std::cmp::Ordering::Equal)
    }

    /// Compare the total RDF order under the same native work-list admission.
    ///
    /// # Errors
    /// Returns physical overflow, admission refusal or native allocator refusal.
    pub fn terms_cmp(
        &self,
        left: &purrdf_core::TermValue,
        right: &purrdf_core::TermValue,
    ) -> Result<std::cmp::Ordering, EvalError> {
        self.terms_cmp_inner(left, right, false)
    }

    fn terms_cmp_inner(
        &self,
        left: &purrdf_core::TermValue,
        right: &purrdf_core::TermValue,
        equality: bool,
    ) -> Result<std::cmp::Ordering, EvalError> {
        let left_nodes = crate::retained::term_layout(left, self)?.nodes;
        let right_nodes = crate::retained::term_layout(right, self)?.nodes;
        let bytes = purrdf_core::TermValue::comparison_workspace_bound(left_nodes.min(right_nodes))
            .ok_or(EvalError::WorkspaceBoundOverflow)?;
        let _temporary =
            self.charge(u64::try_from(bytes).map_err(|_| EvalError::WorkspaceBoundOverflow)?)?;
        let order = if equality {
            left.try_eq(right).map(|equal| {
                if equal {
                    std::cmp::Ordering::Equal
                } else {
                    std::cmp::Ordering::Less
                }
            })
        } else {
            left.try_cmp(right)
        };
        order.map_err(|_| EvalError::AllocationFailed {
            construct: "native term comparison",
        })
    }
    /// Admit and fallibly replace a native producer's vector capacity. Producer
    /// fields retain `allocation` after the vector they cover and never detach it.
    ///
    /// # Errors
    /// Returns layout overflow, admission refusal or allocator failure before growth.
    pub fn reserve_vec<T>(
        &self,
        values: &mut Vec<T>,
        allocation: &mut Option<WorkspaceAllocation>,
        required: usize,
    ) -> Result<(), EvalError> {
        if required <= values.capacity() {
            return Ok(());
        }
        let layout = std::alloc::Layout::array::<T>(required)
            .map_err(|_| EvalError::WorkspaceBoundOverflow)?;
        let next = self
            .charge(u64::try_from(layout.size()).map_err(|_| EvalError::WorkspaceBoundOverflow)?)?;
        let mut replacement = vector(required, "native producer vector")?;
        replacement.append(values);
        *values = replacement;
        *allocation = Some(next);
        Ok(())
    }

    /// Admit geometric vector growth for an append of `additional` elements.
    /// The original buffer remains charged until its replacement is populated.
    ///
    /// # Errors
    /// Returns layout overflow, admission refusal or allocator failure before growth.
    pub fn reserve_vec_for_append<T>(
        &self,
        values: &mut Vec<T>,
        allocation: &mut Option<WorkspaceAllocation>,
        additional: usize,
    ) -> Result<(), EvalError> {
        let capacity = append_capacity::<T>(values.len(), values.capacity(), additional)?;
        self.reserve_vec(values, allocation, capacity)
    }

    /// Admit geometric UTF-8 growth for an append of `additional` bytes.
    ///
    /// # Errors
    /// Returns layout overflow, admission refusal or allocator failure before growth.
    pub fn reserve_string_for_append(
        &self,
        value: &mut String,
        allocation: &mut Option<WorkspaceAllocation>,
        additional: usize,
    ) -> Result<(), EvalError> {
        let capacity = append_capacity::<u8>(value.len(), value.capacity(), additional)?;
        self.reserve_string(value, allocation, capacity)
    }

    /// Admit and fallibly replace a native producer's UTF-8 storage capacity.
    ///
    /// # Errors
    /// Returns admission refusal or allocator failure before any buffer growth.
    pub fn reserve_string(
        &self,
        value: &mut String,
        allocation: &mut Option<WorkspaceAllocation>,
        required: usize,
    ) -> Result<(), EvalError> {
        if required <= value.capacity() {
            return Ok(());
        }
        let layout = std::alloc::Layout::array::<u8>(required)
            .map_err(|_| EvalError::WorkspaceBoundOverflow)?;
        let next = self
            .charge(u64::try_from(layout.size()).map_err(|_| EvalError::WorkspaceBoundOverflow)?)?;
        let mut replacement = String::new();
        replacement
            .try_reserve_exact(required)
            .map_err(|_| EvalError::AllocationFailed {
                construct: "native producer string",
            })?;
        replacement.push_str(value);
        *value = replacement;
        *allocation = Some(next);
        Ok(())
    }
    /// Copy a term through the first-party fallible native clone. Its immutable
    /// carrier preserves RDF identity and retains payload admission after return.
    ///
    /// # Errors
    /// Returns checked physical overflow, admission refusal or allocator failure.
    pub fn clone_term(&self, value: &purrdf_core::TermValue) -> Result<WorkspaceTerm, EvalError> {
        let layout = crate::retained::term_layout(value, self)?;
        let temporary = purrdf_core::TermValue::clone_workspace_bound(layout.nodes)
            .ok_or(EvalError::WorkspaceBoundOverflow)?;
        let temporary =
            self.charge(u64::try_from(temporary).map_err(|_| EvalError::WorkspaceBoundOverflow)?)?;
        let allocation = self.charge(layout.bytes)?;
        let value = value.try_clone().map_err(|_| EvalError::AllocationFailed {
            construct: "native term clone",
        })?;
        drop(temporary);
        Ok(WorkspaceTerm::with_layout(value, allocation, layout))
    }
    fn live_limit(&self) -> Option<&Mutex<LiveLimit>> {
        self.owner.as_ref().and_then(|owner| owner.live_limit())
    }

    pub(crate) fn has_live_limit(&self) -> bool {
        self.live_limit().is_some()
    }

    /// The live bytes the execution may still charge before its live-byte limit refuses a
    /// charge, which stops the execution; `None` without a limit. Reading it changes
    /// nothing, so a caller with optional storage tests it before it allocates.
    pub(crate) fn live_room(&self) -> Option<u64> {
        self.owner.as_ref().and_then(|owner| owner.live_room())
    }

    /// Whether the execution may hold storage that only saves work, beyond the records of
    /// bound nodes it needs: true without a live-byte limit. It decides the two such
    /// holdings of a path with a bound end, evaluating a table before the path it binds and
    /// keeping the pairs of a completed walk back for the forward evaluation. With a limit
    /// neither is taken in general. The one exception is a one-row table over a path of one
    /// predicate step, which is evaluated first, and the certain backward walk of such a
    /// path, whose pairs are its result and whose storage the walk accounts for. Both keep
    /// the live bytes they hold inside the limit. A different rule for these holdings is a
    /// change to this function.
    pub(crate) fn admits_extra_holdings(&self) -> bool {
        self.live_room().is_none()
    }

    pub(crate) fn live_peak(&self) -> u64 {
        self.live_limit().map_or(0, |live| lock(live).peak)
    }

    pub(crate) fn live_denial(&self) -> Option<purrdf_core::TrippedGovernor> {
        self.owner.as_ref().and_then(|owner| owner.live_denial())
    }

    pub(crate) fn settle(&self) {
        if let Some(live) = self.live_limit() {
            lock(live).phase = LivePhase::Settling;
        }
    }

    pub(crate) fn has_failed(&self) -> bool {
        self.owner.as_ref().is_some_and(|owner| owner.has_failed())
    }
    /// Admit output staged across context destruction. The final publication
    /// settles its actual retained layout before it releases execution capacity.
    pub(crate) fn retain(&self, bytes: u64) -> Result<(), EvalError> {
        self.owner
            .as_ref()
            .map_or(Ok(()), |owner| owner.retain(bytes))
    }
    /// Reserve capacity before constructing or growing a native owner.
    ///
    /// # Errors
    /// Returns overflow or the first operational refusal, before allocation.
    pub fn charge(&self, bytes: u64) -> Result<WorkspaceAllocation, EvalError> {
        if self.has_failed() {
            return Err(EvalError::WorkspaceStopped);
        }
        match &self.owner {
            Some(owner) => owner.charge(bytes, self),
            None => Ok(WorkspaceAllocation { owner: None }),
        }
    }
}

/// Admit and allocate one native concrete control. The private recipient moves
/// both outputs directly into an ordered owner: Box before its original grant.
pub(crate) fn box_native<T>(
    value: T,
    workspace: &WorkspaceCapability,
    construct: &'static str,
) -> Result<(Box<T>, WorkspaceAllocation), EvalError> {
    let allocation = workspace.charge(
        u64::try_from(std::alloc::Layout::new::<T>().size())
            .map_err(|_| EvalError::WorkspaceBoundOverflow)?,
    )?;
    let value = purrdf_core::small::try_boxed(value)
        .map_err(|_| EvalError::AllocationFailed { construct })?;
    Ok((value, allocation))
}

impl<E> std::fmt::Debug for Account<E> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WorkspaceAccount")
            .finish_non_exhaustive()
    }
}

struct GrowthOwner<E> {
    account: Shared<Mutex<Account<E>>>,
}
impl<E> std::fmt::Debug for GrowthOwner<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GrowthOwner").finish_non_exhaustive()
    }
}
impl<E: Clone + std::error::Error + Send + Sync + 'static> GrowthAdmission for [GrowthOwner<E>; 1] {
    fn has_failed(&self) -> bool {
        self[0].has_failed()
    }
    fn charge(
        &self,
        bytes: u64,
        capability: &WorkspaceCapability,
    ) -> Result<WorkspaceAllocation, EvalError> {
        self[0].charge(bytes, capability)
    }
    fn retain(&self, bytes: u64) -> Result<(), EvalError> {
        self[0].retain(bytes)
    }
}

impl<E: Clone + std::error::Error + Send + Sync + 'static> GrowthAdmission for GrowthOwner<E> {
    fn has_failed(&self) -> bool {
        lock(&self.account).failed
    }
    fn retain(&self, bytes: u64) -> Result<(), EvalError> {
        self.retain_with(bytes, None)
    }

    fn charge(
        &self,
        bytes: u64,
        _: &WorkspaceCapability,
    ) -> Result<WorkspaceAllocation, EvalError> {
        self.charge_with(bytes, WorkspaceCapability::default())
    }
}

impl<E: Clone + std::error::Error + Send + Sync + 'static> GrowthOwner<E> {
    fn retain_with(&self, bytes: u64, live: Option<&Mutex<LiveLimit>>) -> Result<(), EvalError> {
        let mut account = lock(&self.account);
        if account.failed {
            return Err(EvalError::WorkspaceStopped);
        }
        let base = account
            .base
            .checked_add(bytes)
            .ok_or(EvalError::WorkspaceBoundOverflow)?;
        let total = base
            .checked_add(account.children)
            .and_then(|bytes| bytes.checked_add(account.control))
            .ok_or(EvalError::WorkspaceBoundOverflow)?;
        account.resize(total, live)?;
        account.base = base;
        drop(account);
        Ok(())
    }
    fn charge_with(
        &self,
        bytes: u64,
        capability: WorkspaceCapability,
    ) -> Result<WorkspaceAllocation, EvalError> {
        let owner_bytes = u64::try_from(size_of::<WorkspaceCharge<E>>())
            .map_err(|_| EvalError::WorkspaceBoundOverflow)?;
        let bytes = bytes
            .checked_add(owner_bytes)
            .ok_or(EvalError::WorkspaceBoundOverflow)?;
        let workspace = QueryWorkspace {
            account: Some(self.account.clone()),
            capability,
            direct_failure: None,
        };
        let charge = workspace.charge(bytes)?;
        // The concrete box layout was admitted along with the payload above.
        let charge =
            purrdf_core::small::try_boxed_one(charge).map_err(|_| EvalError::AllocationFailed {
                construct: "workspace allocation owner",
            })?;
        Ok(WorkspaceAllocation {
            owner: Some(charge),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LivePhase {
    Evaluating,
    Denied,
    Settling,
}

#[derive(Debug)]
struct LiveLimit {
    limit: u64,
    peak: u64,
    phase: LivePhase,
}

#[derive(Debug)]
struct CappedGrowthOwner<E> {
    owner: GrowthOwner<E>,
    live: Mutex<LiveLimit>,
}

impl<E: Clone + std::error::Error + Send + Sync + 'static> GrowthAdmission
    for CappedGrowthOwner<E>
{
    fn has_failed(&self) -> bool {
        self.owner.has_failed()
    }
    fn live_limit(&self) -> Option<&Mutex<LiveLimit>> {
        Some(&self.live)
    }
    fn live_denial(&self) -> Option<purrdf_core::TrippedGovernor> {
        if lock(&self.owner.account).failed {
            return None;
        }
        let live = lock(&self.live);
        if live.phase != LivePhase::Denied {
            return None;
        }
        Some(purrdf_core::TrippedGovernor::Budget {
            dimension: purrdf_core::ResourceDimension::LiveBytes,
            limit: live.limit,
            consumed: live.peak,
        })
    }
    fn live_room(&self) -> Option<u64> {
        let account = lock(&self.owner.account);
        let total = account
            .base
            .saturating_add(account.children)
            .saturating_add(account.control);
        drop(account);
        let live = lock(&self.live);
        Some(if live.phase == LivePhase::Evaluating {
            live.limit.saturating_sub(total)
        } else {
            0
        })
    }
    fn charge(
        &self,
        bytes: u64,
        capability: &WorkspaceCapability,
    ) -> Result<WorkspaceAllocation, EvalError> {
        self.owner.charge_with(bytes, capability.clone())
    }
    fn retain(&self, bytes: u64) -> Result<(), EvalError> {
        self.owner.retain_with(bytes, Some(&self.live))
    }
}

struct Account<E> {
    reservation: OwnedWorkspaceReservation<E>,
    base: u64,
    control: u64,
    children: u64,
    failure: Option<E>,
    failed: bool,
}

impl<E> Account<E> {
    fn resize(&mut self, total: u64, live: Option<&Mutex<LiveLimit>>) -> Result<(), EvalError> {
        if let Some(live) = live {
            let mut live = lock(live);
            if live.phase != LivePhase::Settling
                // Refunds still reach the host while a denial is pending.
                && total > self.base + self.children + self.control
                && (total > live.limit || live.phase == LivePhase::Denied)
            {
                live.phase = LivePhase::Denied;
                drop(live);
                return Err(EvalError::WorkspaceStopped);
            }
        }
        if let Err(error) = self.reservation.resize(total) {
            self.failure = Some(error);
            self.failed = true;
            return Err(EvalError::WorkspaceStopped);
        }
        if let Some(live) = live {
            let mut live = lock(live);
            if live.phase == LivePhase::Evaluating {
                live.peak = live.peak.max(total);
            }
        }
        Ok(())
    }
}

/// Resident execution has no account; operational execution shares its actual
/// owned reservation, including the first failure a non-latching adapter returns.
pub(crate) struct QueryWorkspace<E> {
    account: Option<Shared<Mutex<Account<E>>>>,
    capability: WorkspaceCapability,
    direct_failure: Option<SharedWorkspace<Mutex<Option<E>>>>,
}

impl<E> Clone for QueryWorkspace<E> {
    fn clone(&self) -> Self {
        Self {
            account: self.account.clone(),
            capability: self.capability.clone(),
            direct_failure: self.direct_failure.clone(),
        }
    }
}

impl<E> std::fmt::Debug for QueryWorkspace<E> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("QueryWorkspace")
            .field("bounded", &self.account.is_some())
            .finish_non_exhaustive()
    }
}

use purrdf_core::dataset_view::lock_read_state as lock;

impl<E> QueryWorkspace<E> {
    pub(crate) fn control_bytes() -> Result<u64, EvalError> {
        Self::control_bytes_with_live(false)
    }

    #[cfg(test)]
    pub(crate) fn admitted_live_bytes(&self) -> u64 {
        let account = lock(self.account.as_ref().expect("admitted test workspace"));
        account.base + account.children + account.control
    }

    pub(crate) fn control_bytes_with_live(live: bool) -> Result<u64, EvalError> {
        let growth = if live {
            size_of::<CappedGrowthOwner<E>>()
        } else {
            size_of::<GrowthOwner<E>>()
        };
        fallible_shared_layout::<Mutex<Account<E>>>()?
            .checked_add(fallible_shared_layout::<Box<dyn GrowthAdmission>>()?)
            .and_then(|bytes| bytes.checked_add(u64::try_from(growth).ok()?))
            .ok_or(EvalError::WorkspaceBoundOverflow)
    }
    pub(crate) const fn resident() -> Self {
        Self {
            account: None,
            capability: WorkspaceCapability { owner: None },
            direct_failure: None,
        }
    }

    /// Borrow an already-owned native authority without constructing a second account.
    pub(crate) fn with_capability(capability: &WorkspaceCapability) -> Self {
        Self {
            account: None,
            capability: capability.clone(),
            direct_failure: None,
        }
    }

    pub(crate) fn owned(
        reservation: OwnedWorkspaceReservation<E>,
        bytes: u64,
    ) -> Result<Self, EvalError>
    where
        E: Clone + std::error::Error + Send + Sync + 'static,
    {
        Self::owned_with_live_limit(reservation, bytes, None)
    }

    pub(crate) fn owned_with_live_limit(
        reservation: OwnedWorkspaceReservation<E>,
        bytes: u64,
        live_limit: Option<u64>,
    ) -> Result<Self, EvalError>
    where
        E: Clone + std::error::Error + Send + Sync + 'static,
    {
        let control = Self::control_bytes_with_live(live_limit.is_some())?;
        // The factory caller reserves this complete layout before construction.
        let account = Shared::try_new(Mutex::new(Account {
            reservation,
            base: bytes,
            control,
            children: 0,
            failure: None,
            failed: false,
        }))
        .map_err(|_| EvalError::AllocationFailed {
            construct: "workspace account",
        })?;
        let owner = GrowthOwner {
            account: account.clone(),
        };
        let allocation_failed = |_| EvalError::AllocationFailed {
            construct: "workspace capability owner",
        };
        let owner: Box<dyn GrowthAdmission> = if let Some(limit) = live_limit {
            let total = bytes
                .checked_add(control)
                .ok_or(EvalError::WorkspaceBoundOverflow)?;
            let fits = total <= limit;
            // Controls below the floor serve only to publish the refusal.
            purrdf_core::small::try_boxed(CappedGrowthOwner {
                owner,
                live: Mutex::new(LiveLimit {
                    limit,
                    peak: if fits { total } else { 0 },
                    phase: if fits {
                        LivePhase::Evaluating
                    } else {
                        LivePhase::Denied
                    },
                }),
            })
            .map_err(allocation_failed)?
        } else {
            purrdf_core::small::try_boxed_one(owner).map_err(allocation_failed)?
        };
        let owner = Shared::try_new(owner).map_err(|_| EvalError::AllocationFailed {
            construct: "workspace capability",
        })?;
        Ok(Self {
            account: Some(account),
            capability: WorkspaceCapability { owner: Some(owner) },
            direct_failure: None,
        })
    }

    pub(crate) const fn is_bounded(&self) -> bool {
        self.account.is_some()
    }
}

/// Actual first-party shared header and payload, including alignment.
pub(crate) fn fallible_shared_layout<T>() -> Result<u64, EvalError> {
    u64::try_from(Shared::<T>::allocation_layout().size())
        .map_err(|_| EvalError::WorkspaceBoundOverflow)
}

/// Actual std Arc layout for resident/shared owners not yet at the fallible home.
pub(crate) fn shared_layout<T>() -> Result<u64, EvalError> {
    let (layout, _) = std::alloc::Layout::new::<[usize; 2]>()
        .extend(std::alloc::Layout::new::<T>())
        .map_err(|_| EvalError::WorkspaceBoundOverflow)?;
    u64::try_from(layout.pad_to_align().size()).map_err(|_| EvalError::WorkspaceBoundOverflow)
}

impl<E: Clone> QueryWorkspace<E> {
    /// Retain direct errors even for a fallible source with no live-memory budget.
    /// Bounded sources already retain the same first cause in their original account.
    pub(crate) fn capture_direct_errors(mut self) -> Result<Self, EvalError> {
        if self.account.is_none() && self.direct_failure.is_none() {
            self.direct_failure = Some(SharedWorkspace::new_admitted(
                Mutex::new(None),
                &self.capability,
            )?);
        }
        Ok(self)
    }

    pub(crate) fn source_error(&self, error: E) -> EvalError
    where
        E: std::fmt::Display,
    {
        if let Some(account) = &self.account {
            let mut account = lock(account);
            if !account.failed {
                account.failure = Some(error);
                account.failed = true;
            }
            EvalError::WorkspaceStopped
        } else if let Some(failure) = &self.direct_failure {
            let mut failure = lock(failure);
            if failure.is_none() {
                *failure = Some(error);
            }
            EvalError::WorkspaceStopped
        } else {
            EvalError::source_read(error)
        }
    }

    pub(crate) fn take_failure(&self) -> Option<E> {
        self.account
            .as_ref()
            .and_then(|account| lock(account).failure.take())
            .or_else(|| {
                self.direct_failure
                    .as_ref()
                    .and_then(|failure| lock(failure).take())
            })
    }

    #[cfg(test)]
    pub(crate) fn has_failed(&self) -> bool {
        self.account
            .as_ref()
            .is_some_and(|account| lock(account).failed)
    }

    /// Admit a new owner before it allocates. Its charge cannot be released before
    /// the allocation itself: callers place the charge after the covered payload.
    pub(crate) fn charge(&self, bytes: u64) -> Result<WorkspaceCharge<E>, EvalError>
    where
        E: std::error::Error + Send + Sync + 'static,
    {
        if let Some(account) = &self.account {
            let mut account = lock(account);
            if account.failed {
                return Err(EvalError::WorkspaceStopped);
            }
            let children = account
                .children
                .checked_add(bytes)
                .ok_or(EvalError::WorkspaceBoundOverflow)?;
            let total = account
                .base
                .checked_add(children)
                .and_then(|bytes| bytes.checked_add(account.control))
                .ok_or(EvalError::WorkspaceBoundOverflow)?;
            account.resize(total, self.capability.live_limit())?;
            account.children = children;
        }
        Ok(WorkspaceCharge {
            native: if self.account.is_none() {
                Some(self.capability.charge(bytes)?)
            } else {
                None
            },
            workspace: self.clone(),
            bytes,
        })
    }
}

impl<E: Clone + std::error::Error + Send + Sync + 'static> QueryWorkspace<E> {
    pub(crate) fn capability(&self) -> WorkspaceCapability {
        self.capability.clone()
    }
    /// Resize the execution's certified base while preserving independently
    /// admitted child owners. Logical overflow is distinct from a backend refusal.
    pub(crate) fn set_base(&self, bytes: u64) -> Result<(), EvalError> {
        self.update_base(|_| Ok(bytes))
    }

    /// Release only the base bytes transferred from the retained publication.
    pub(crate) fn release_retained_base(&self, bytes: u64) -> Result<(), EvalError> {
        if bytes == 0 {
            return Ok(());
        }
        self.update_base(|base| {
            base.checked_sub(bytes)
                .ok_or(EvalError::WorkspaceBoundOverflow)
        })
    }

    fn update_base(
        &self,
        update: impl FnOnce(u64) -> Result<u64, EvalError>,
    ) -> Result<(), EvalError> {
        if let Some(account) = &self.account {
            let mut account = lock(account);
            if account.failed {
                return Err(EvalError::WorkspaceStopped);
            }
            let bytes = update(account.base)?;
            let total = bytes
                .checked_add(account.children)
                .and_then(|bytes| bytes.checked_add(account.control))
                .ok_or(EvalError::WorkspaceBoundOverflow)?;
            account.resize(total, self.capability.live_limit())?;
            account.base = bytes;
        }
        Ok(())
    }
}

/// One engine-owned allocation's admission. Clone the enclosing payload owner,
/// never this individual charge: sharing one allocation shares one reservation.
pub(crate) struct WorkspaceCharge<E: Clone> {
    native: Option<WorkspaceAllocation>,
    workspace: QueryWorkspace<E>,
    bytes: u64,
}

impl<E: Clone> std::fmt::Debug for WorkspaceCharge<E> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WorkspaceCharge")
            .field("bytes", &self.bytes)
            .finish_non_exhaustive()
    }
}

impl<E: Clone + std::error::Error + Send + Sync + 'static> AllocationOwner for WorkspaceCharge<E> {
    fn transfer_to_publication(&mut self, bytes: u64) -> Result<(), EvalError> {
        let remaining = self
            .bytes
            .checked_sub(bytes)
            .ok_or(EvalError::WorkspaceBoundOverflow)?;
        if let Some(account) = &self.workspace.account {
            let mut account = lock(account);
            if account.failed {
                return Err(EvalError::WorkspaceStopped);
            }
            let base = account
                .base
                .checked_add(bytes)
                .ok_or(EvalError::WorkspaceBoundOverflow)?;
            let children = account
                .children
                .checked_sub(bytes)
                .expect("a publication retains only its originally admitted payload");
            // The total reservation is unchanged: transfer, never recharge.
            // Drop still refunds this charge's remaining concrete owner layout.
            account.base = base;
            account.children = children;
        } else if let Some(native) = &mut self.native {
            native.transfer_to_publication(bytes)?;
        }
        self.bytes = remaining;
        Ok(())
    }

    fn resize(&mut self, bytes: u64) -> Result<(), EvalError> {
        let bytes = bytes
            .checked_add(
                u64::try_from(size_of::<Self>()).map_err(|_| EvalError::WorkspaceBoundOverflow)?,
            )
            .ok_or(EvalError::WorkspaceBoundOverflow)?;
        if let Some(account) = &self.workspace.account {
            let mut account = lock(account);
            if account.failed {
                return Err(EvalError::WorkspaceStopped);
            }
            let children = account
                .children
                .checked_sub(self.bytes)
                .expect("an owner resizes only its own charge")
                .checked_add(bytes)
                .ok_or(EvalError::WorkspaceBoundOverflow)?;
            let total = account
                .base
                .checked_add(children)
                .and_then(|bytes| bytes.checked_add(account.control))
                .ok_or(EvalError::WorkspaceBoundOverflow)?;
            account.resize(total, self.workspace.capability.live_limit())?;
            account.children = children;
        }
        if let Some(native) = &mut self.native {
            native.resize(bytes)?;
        }
        self.bytes = bytes;
        Ok(())
    }
}

impl<E: Clone> Drop for WorkspaceCharge<E> {
    fn drop(&mut self) {
        if let Some(account) = &self.workspace.account {
            let mut account = lock(account);
            let children = account
                .children
                .checked_sub(self.bytes)
                .expect("workspace owner releases only its own charge");
            let bytes = account
                .base
                .checked_add(children)
                .and_then(|bytes| bytes.checked_add(account.control))
                .expect("shrinking child capacity cannot overflow");
            match account.reservation.resize(bytes) {
                Ok(()) => account.children = children,
                Err(error) => {
                    if !account.failed {
                        account.failure = Some(error);
                        account.failed = true;
                    }
                }
            }
        }
    }
}

/// Fallible vector capacity creation, after the owner has admitted its layout.
pub(crate) fn vector<T>(capacity: usize, construct: &'static str) -> Result<Vec<T>, EvalError> {
    let mut vector = Vec::new();
    vector
        .try_reserve_exact(capacity)
        .map_err(|_| EvalError::AllocationFailed { construct })?;
    Ok(vector)
}

pub(crate) fn string(value: &str, construct: &'static str) -> Result<String, EvalError> {
    let mut string = String::new();
    string
        .try_reserve_exact(value.len())
        .map_err(|_| EvalError::AllocationFailed { construct })?;
    string.push_str(value);
    Ok(string)
}

/// Measure a Display value without an output allocation, then admit and render
/// into one fallibly reserved buffer. Display implementations used here render
/// borrowed diagnostic fields; the two passes must have identical output.
pub(crate) fn display_len(value: &(impl core::fmt::Display + ?Sized)) -> Result<usize, EvalError> {
    use core::fmt::Write;
    struct Counter(usize);
    impl Write for Counter {
        fn write_str(&mut self, text: &str) -> core::fmt::Result {
            self.0 = self.0.checked_add(text.len()).ok_or(core::fmt::Error)?;
            Ok(())
        }
    }
    let mut counter = Counter(0);
    write!(&mut counter, "{value}").map_err(|_| EvalError::WorkspaceBoundOverflow)?;
    Ok(counter.0)
}

pub(crate) fn format_exact(
    value: &(impl core::fmt::Display + ?Sized),
    length: usize,
    construct: &'static str,
) -> Result<String, EvalError> {
    use core::fmt::Write;
    let mut text = String::new();
    text.try_reserve_exact(length)
        .map_err(|_| EvalError::AllocationFailed { construct })?;
    struct Bounded<'a> {
        text: &'a mut String,
        length: usize,
    }
    impl Write for Bounded<'_> {
        fn write_str(&mut self, text: &str) -> core::fmt::Result {
            if self
                .text
                .len()
                .checked_add(text.len())
                .is_none_or(|n| n > self.length)
            {
                return Err(core::fmt::Error);
            }
            self.text.push_str(text);
            Ok(())
        }
    }
    write!(
        &mut Bounded {
            text: &mut text,
            length
        },
        "{value}"
    )
    .map_err(|_| EvalError::UnstableNativeDiagnostic)?;
    if text.len() != length {
        return Err(EvalError::UnstableNativeDiagnostic);
    }
    Ok(text)
}

pub(crate) fn render(
    workspace: &WorkspaceCapability,
    value: &EvalError,
    construct: &'static str,
) -> Result<(String, WorkspaceAllocation), EvalError> {
    let length = display_len(value)?;
    let admission =
        workspace.charge(u64::try_from(length).map_err(|_| EvalError::WorkspaceBoundOverflow)?)?;
    let text = format_exact(value, length, construct)?;
    Ok((text, admission))
}
// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

#[cfg(test)]
pub(crate) mod owned_row_regressions {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    use super::QueryWorkspace;
    use crate::{
        EvalError,
        solution::{RowBag, RowsBuilder, Solution},
    };
    use purrdf_core::{TermId, WorkspaceReservation};

    #[derive(Debug)]
    pub(crate) struct Ledger {
        pub(crate) live: AtomicU64,
        pub(crate) clones: Arc<AtomicUsize>,
        limit: u64,
    }

    #[derive(Debug)]
    pub(crate) struct Refusal {
        pub(crate) identity: u64,
        clones: Arc<AtomicUsize>,
    }
    impl Clone for Refusal {
        fn clone(&self) -> Self {
            self.clones.fetch_add(1, Ordering::Relaxed);
            Self {
                identity: self.identity,
                clones: self.clones.clone(),
            }
        }
    }
    impl std::fmt::Display for Refusal {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("non-latching reservation refusal")
        }
    }
    impl std::error::Error for Refusal {}

    impl thin_rust_error::StructuredError for Refusal {
        thin_rust_error::error_visit! {
            @record self { identity, clones } => "test-workspace-refusal" {
                "identity" => Unsigned(u128::from(self.identity)),
            }
        }
    }

    #[test]
    fn resident_composed_read_retains_first_direct_cause_across_clones() {
        #[derive(Debug, Clone)]
        struct NoRender(u64);
        impl core::fmt::Display for NoRender {
            fn fmt(&self, _: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                panic!("retaining a direct read refusal must not render it")
            }
        }
        impl std::error::Error for NoRender {}
        let workspace = QueryWorkspace::<NoRender>::resident()
            .capture_direct_errors()
            .unwrap();
        let retained = workspace.clone().capture_direct_errors().unwrap();
        assert!(matches!(
            workspace.source_error(NoRender(71)),
            EvalError::WorkspaceStopped
        ));
        assert!(matches!(
            retained.source_error(NoRender(72)),
            EvalError::WorkspaceStopped
        ));
        drop(workspace);
        assert_eq!(retained.take_failure().unwrap().0, 71);
        assert!(retained.take_failure().is_none());
    }

    #[derive(Debug)]
    struct Reservation {
        ledger: Arc<Ledger>,
    }
    impl WorkspaceReservation for Reservation {
        type Error = Refusal;
        fn resize(&mut self, bytes: u64) -> Result<(), Refusal> {
            if bytes > self.ledger.limit {
                return Err(Refusal {
                    identity: 7,
                    clones: self.ledger.clones.clone(),
                });
            }
            self.ledger.live.store(bytes, Ordering::Relaxed);
            Ok(())
        }
    }
    impl Drop for Reservation {
        fn drop(&mut self) {
            self.ledger.live.store(0, Ordering::Relaxed);
        }
    }

    pub(crate) fn account(limit: u64) -> (QueryWorkspace<Refusal>, Arc<Ledger>, u64) {
        let base = QueryWorkspace::<Refusal>::control_bytes().expect("concrete account layout");
        assert!(base <= limit);
        let ledger = Arc::new(Ledger {
            live: AtomicU64::new(base),
            clones: Arc::new(AtomicUsize::new(0)),
            limit,
        });
        // This test fixture is constructed before exercising engine allocations.
        let reservation: purrdf_core::OwnedWorkspaceReservation<Refusal> = Box::new(Reservation {
            ledger: ledger.clone(),
        });
        (
            QueryWorkspace::owned(reservation, 0).expect("pre-admitted account controls"),
            ledger,
            base,
        )
    }

    #[test]
    fn live_ceiling_refund_and_settlement_keep_the_original_host_reservation() {
        use purrdf_core::{ResourceDimension, TrippedGovernor};

        let control = QueryWorkspace::<Refusal>::control_bytes_with_live(true).unwrap();
        let owner = u64::try_from(size_of::<super::WorkspaceCharge<Refusal>>()).unwrap();
        let limit = control + owner + 32;
        let ledger = Arc::new(Ledger {
            live: AtomicU64::new(control),
            clones: Arc::new(AtomicUsize::new(0)),
            limit,
        });
        let workspace = QueryWorkspace::owned_with_live_limit(
            Box::new(Reservation {
                ledger: Arc::clone(&ledger),
            }),
            0,
            Some(limit),
        )
        .expect("admitted capped workspace");
        let capability = workspace.capability();
        let governor = crate::GovernorState::with_workspace(
            &crate::QueryGovernors::UNBOUNDED.with_max_live_bytes(limit),
            capability.clone(),
        );

        let grant = capability.charge(32).expect("exact live ceiling");
        assert_eq!(ledger.live.load(Ordering::Relaxed), limit);
        assert!(matches!(
            capability.charge(1),
            Err(EvalError::WorkspaceStopped)
        ));
        assert_eq!(ledger.live.load(Ordering::Relaxed), limit);
        assert!(
            workspace.take_failure().is_none(),
            "refusal occurs before calling the host"
        );

        drop(grant);
        assert_eq!(ledger.live.load(Ordering::Relaxed), control);
        let expected = TrippedGovernor::Budget {
            dimension: ResourceDimension::LiveBytes,
            limit,
            consumed: limit,
        };
        assert_eq!(governor.record_live_denial(), Some(expected));
        assert!(matches!(
            capability.charge(33),
            Err(EvalError::WorkspaceStopped)
        ));
        assert_eq!(
            workspace
                .take_failure()
                .expect("settlement still uses host capacity")
                .identity,
            7
        );
        assert_eq!(governor.tripped(), Some(expected));
        assert_eq!(governor.consumed_in(ResourceDimension::LiveBytes), limit);
    }

    #[test]
    fn copied_integer_keeps_exact_native_grant_and_refunds_original_account() {
        let input = purrdf_xsd::exact::Integer::from_i128(i128::MAX);
        let input = input.try_mul(&input).unwrap();
        let (workspace, ledger, base) = account(1_000_000);
        let capability = workspace.capability();
        let payload_bytes = input.limb_len() * u64::try_from(size_of::<u64>()).unwrap();
        let ordinary_grant = capability.charge(payload_bytes).unwrap();
        let expected_live = ledger.live.load(Ordering::Relaxed);
        drop(ordinary_grant);
        assert_eq!(ledger.live.load(Ordering::Relaxed), base);
        let copy = capability.copy_integer(&input).unwrap();
        assert_eq!(*copy, input);
        let retained = ledger.live.load(Ordering::Relaxed);
        assert_eq!(retained, expected_live, "one native limb-buffer grant");
        drop(capability);
        drop(workspace);
        assert_eq!(ledger.live.load(Ordering::Relaxed), retained);
        drop(copy);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);

        let (workspace, ledger, _) = account(base);
        let failure = workspace.capability().copy_integer(&input).unwrap_err();
        assert!(matches!(failure, EvalError::WorkspaceStopped));
        assert_eq!(ledger.live.load(Ordering::Relaxed), base);
        assert_eq!(workspace.take_failure().unwrap().identity, 7);
        drop(workspace);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
    }

    struct DropCursor {
        ledger: Arc<Ledger>,
        drops: Arc<AtomicUsize>,
        base: u64,
        admitted: bool,
    }

    impl crate::PfCursor for DropCursor {
        fn next(&mut self) -> Result<Option<crate::PfRow>, EvalError> {
            Ok(None)
        }
    }

    impl Drop for DropCursor {
        fn drop(&mut self) {
            let live = self.ledger.live.load(Ordering::Relaxed);
            if self.admitted {
                assert!(
                    live > self.base,
                    "the original cursor grant covers destruction"
                );
            } else {
                assert_eq!(live, self.base, "a refused birth owns no cursor control");
            }
            self.drops.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn native_cursor_retains_control_until_drop_and_refuses_raw_extraction() {
        let (workspace, ledger, base) = account(4096);
        let capability = workspace.capability();
        let drops = Arc::new(AtomicUsize::new(0));
        let mut cursor = crate::WorkspaceCursor::new(
            DropCursor {
                ledger: ledger.clone(),
                drops: drops.clone(),
                base,
                admitted: true,
            },
            &capability,
            "native cursor control",
        )
        .unwrap();
        assert!(cursor.next().unwrap().is_none());
        drop(workspace);
        assert!(ledger.live.load(Ordering::Relaxed) > base);
        assert!(matches!(
            cursor.into_resident(),
            Err(EvalError::WorkspaceUnpriced(
                "raw extraction of a bounded native cursor"
            ))
        ));
        assert_eq!(drops.load(Ordering::Relaxed), 1);
        assert_eq!(ledger.live.load(Ordering::Relaxed), base);
        drop(capability);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn native_cursor_control_refusal_preserves_original_typed_cause() {
        let base = QueryWorkspace::<Refusal>::control_bytes().unwrap();
        let (workspace, ledger, _) = account(base);
        let capability = workspace.capability();
        let drops = Arc::new(AtomicUsize::new(0));
        let error = crate::WorkspaceCursor::new(
            DropCursor {
                ledger: ledger.clone(),
                drops: drops.clone(),
                base,
                admitted: false,
            },
            &capability,
            "native cursor control",
        )
        .unwrap_err();
        assert!(matches!(error, EvalError::WorkspaceStopped));
        assert_eq!(drops.load(Ordering::Relaxed), 1);
        assert_eq!(ledger.live.load(Ordering::Relaxed), base);
        assert_eq!(workspace.take_failure().unwrap().identity, 7);
        assert_eq!(ledger.clones.load(Ordering::Relaxed), 0);
        assert!(matches!(
            capability.charge(1),
            Err(EvalError::WorkspaceStopped)
        ));
        drop(workspace);
        drop(capability);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn resident_cursor_uses_the_same_control_body_and_moves_without_copying() {
        let (workspace, ledger, base) = account(4096);
        let drops = Arc::new(AtomicUsize::new(0));
        let cursor = crate::WorkspaceCursor::new(
            DropCursor {
                ledger: ledger.clone(),
                drops: drops.clone(),
                base,
                admitted: false,
            },
            &super::WorkspaceCapability::resident(),
            "native cursor control",
        )
        .unwrap();
        let mut cursor = cursor.into_resident().unwrap();
        assert!(cursor.next().unwrap().is_none());
        assert_eq!(drops.load(Ordering::Relaxed), 0);
        drop(cursor);
        assert_eq!(drops.load(Ordering::Relaxed), 1);
        assert_eq!(ledger.live.load(Ordering::Relaxed), base);
        drop(workspace);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn native_term_publication_moves_admission_without_a_second_payload_charge() {
        let (workspace, ledger, base) = account(2048);
        let capability = workspace.capability();
        let value = purrdf_core::TermValue::Iri(format!("http://example.org/{}", "x".repeat(1024)));
        let owned = capability.clone_term(&value).expect("one admitted payload");
        let bytes = owned.layout(&capability).unwrap().bytes;
        let published = owned
            .retain_for_publication(&capability)
            .expect("transfer fits without admitting a second copy");
        assert_eq!(published, value);
        assert_eq!(ledger.live.load(Ordering::Relaxed), base + bytes);
        drop(published);
        workspace.set_base(0).unwrap();
        assert_eq!(ledger.live.load(Ordering::Relaxed), base);
        drop(capability);
        drop(workspace);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn prepared_native_query_and_slots_retain_the_original_account() {
        let (workspace, ledger, base) = account(u64::MAX);
        let capability = workspace.capability();
        let engine = crate::NativeSparqlEngine::new();
        let query = "SELECT ?candidate WHERE { VALUES ?candidate { <https://example.org/item> } }";
        let prepared = engine
            .prepare_query_admitted(query, None, &crate::QueryOptions::default(), &capability)
            .expect("original admitted parser and cache");
        let live = ledger.live.load(Ordering::Relaxed);
        assert!(live > base);
        let shared = prepared.clone();
        assert_eq!(ledger.live.load(Ordering::Relaxed), live);
        let execution = engine
            .prepare_execution_admitted(
                query,
                None,
                &["candidate"],
                &crate::QueryOptions::default(),
                &capability,
            )
            .expect("original native plan and parameter slots");
        assert_eq!(execution.slot("candidate"), Some(0));
        assert_eq!(execution.slot("missing"), None);
        drop(engine);
        drop(prepared);
        drop(shared);
        drop(capability);
        drop(workspace);
        assert!(ledger.live.load(Ordering::Relaxed) > base);
        assert_eq!(execution.slot("candidate"), Some(0));
        drop(execution);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn governed_native_materialization_survives_execution_and_account_scope() {
        let (workspace, ledger, _) = account(u64::MAX);
        let capability = workspace.capability();
        let engine = crate::NativeSparqlEngine::new();
        let dataset = purrdf_core::RdfDatasetBuilder::new()
            .freeze()
            .expect("empty native dataset");
        let mut execution = engine
            .prepare_execution_admitted(
                "SELECT ?candidate WHERE { VALUES ?candidate { <https://example.org/item> } }",
                None,
                &[],
                &crate::QueryOptions::default(),
                &capability,
            )
            .expect("native prepared query");
        let receipt = engine
            .execute_governed_admitted(
                &mut execution,
                &dataset,
                &crate::QueryOptions::default(),
                &crate::QueryGovernors::UNBOUNDED,
                &capability,
                |outcome| {
                    let crate::InternedOutcome::Solutions(solutions) = outcome else {
                        panic!("SELECT solutions");
                    };
                    let row = solutions.rows().first().expect("original VALUES row");
                    solutions.try_cell_owned(row, 0, &capability)
                },
            )
            .expect("original governed visitor");
        drop(execution);
        drop(engine);
        drop(capability);
        drop(workspace);
        assert!(ledger.live.load(Ordering::Relaxed) > 0);
        let cell = receipt.consume(
            |cell, _, _| cell.expect("native term admission").expect("bound cell"),
            |_| panic!("unbounded query cannot certify an exhausted prefix"),
        );
        assert!(ledger.live.load(Ordering::Relaxed) > 0);
        assert_eq!(
            &*cell,
            &purrdf_core::TermValue::iri("https://example.org/item")
        );
        drop(cell);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn native_preparation_refusal_keeps_the_original_typed_identity() {
        let base = QueryWorkspace::<Refusal>::control_bytes().expect("account layout");
        let (workspace, ledger, _) = account(base);
        let engine = crate::NativeSparqlEngine::new();
        let result = engine.prepare_execution_admitted(
            "SELECT ?candidate WHERE { VALUES ?candidate { <https://example.org/item> } }",
            None,
            &["candidate"],
            &crate::QueryOptions::default(),
            &workspace.capability(),
        );
        let Err(crate::EvaluationFailure::Evaluation(error)) = result else {
            panic!("native preparation must publish its original typed refusal");
        };
        assert!(matches!(error, EvalError::WorkspaceStopped));
        assert_eq!(
            workspace
                .take_failure()
                .expect("original reservation failure")
                .identity,
            7
        );
        assert_eq!(ledger.live.load(Ordering::Relaxed), base);
        drop(error);
        drop(engine);
        drop(workspace);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn published_ordered_membership_keeps_original_arena_until_final_owner_drop() {
        let (workspace, ledger, base) = account(u64::MAX);
        let capability = workspace.capability();
        let members = super::AdmittedOrderedSet::from_iter_admitted([9_u64, 1, 9, 4], &capability)
            .expect("admitted membership");
        let published = super::SharedWorkspace::new_admitted(members, &capability)
            .expect("admitted immutable publication");
        let live = ledger.live.load(Ordering::Relaxed);
        assert!(live > base);
        let clone = published.clone();
        assert_eq!(
            ledger.live.load(Ordering::Relaxed),
            live,
            "sharing cannot acquire another arena"
        );
        drop(published);
        drop(capability);
        drop(workspace);
        assert_eq!(ledger.live.load(Ordering::Relaxed), live);
        assert_eq!((&clone).into_iter().copied().collect::<Vec<_>>(), [1, 4, 9]);
        drop(clone);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn declared_domains_retain_native_iris_membership_and_control_after_scope_drop() {
        use crate::{CandidateDomains, DomainTag};
        let a = DomainTag::parse("http://example.org/domain/a?q=1#f").unwrap();
        let b = DomainTag::parse("http://example.org/domain/b").unwrap();
        let (workspace, ledger, base) = account(u64::MAX);
        let capability = workspace.capability();
        let domains =
            CandidateDomains::within_admitted([b.clone(), a.clone(), b.clone()], &capability)
                .unwrap();
        let live = ledger.live.load(Ordering::Relaxed);
        assert!(live > base);
        let retained = domains.clone();
        assert_eq!(ledger.live.load(Ordering::Relaxed), live);
        drop(domains);
        drop(capability);
        drop(workspace);
        assert_eq!(ledger.live.load(Ordering::Relaxed), live);
        let tags = retained.tags().unwrap();
        assert_eq!(tags.len(), 2);
        let first = tags.iter().next().unwrap();
        assert_eq!(first.as_iri().query(), Some("q=1"));
        assert_eq!(first.as_iri().fragment(), Some("f"));
        assert!(retained.admits(&a));
        assert!(retained.intersects(&CandidateDomains::within([a.clone()])));
        assert!(!retained.intersects(&CandidateDomains::within([
            DomainTag::parse("http://example.org/domain/c").unwrap()
        ])));
        drop(retained);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
        assert_eq!(a.as_str(), "http://example.org/domain/a?q=1#f");
        assert_eq!(b.as_str(), "http://example.org/domain/b");
    }

    #[test]
    fn ordered_membership_refuses_first_arena_before_publication() {
        let base = QueryWorkspace::<Refusal>::control_bytes().expect("concrete account layout");
        let (workspace, ledger, _) = account(base);
        let capability = workspace.capability();
        let mut members = super::AdmittedOrderedSet::new(&capability);
        assert!(matches!(
            members.insert(7_u64),
            Err(EvalError::WorkspaceStopped)
        ));
        assert!(members.is_empty());
        assert_eq!(ledger.live.load(Ordering::Relaxed), base);
        assert_eq!(
            workspace
                .take_failure()
                .expect("original typed cause")
                .identity,
            7
        );
        drop(members);
        drop(capability);
        drop(workspace);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn compiled_expression_retains_original_constant_buffers_after_authored_tree_drop() {
        use purrdf_sparql_algebra::{Expression, Function, Literal};
        let expression = Expression::FunctionCall(
            Function::Contains,
            vec![
                Expression::Literal(Literal::new_simple("x".repeat(48 * 1024))),
                Expression::Literal(Literal::new_simple("x")),
            ]
            .into(),
        );
        let (workspace, ledger, base) = account(131_072);
        let capability = workspace.capability();
        let program = crate::vm::ExprProgram::compile_admitted(&expression, &capability).unwrap();
        let program = super::SharedWorkspace::new_admitted(program, &capability).unwrap();
        drop(expression);
        let live = ledger.live.load(Ordering::Relaxed);
        assert!(live > base + 48 * 1024);
        let clone = program.clone();
        assert_eq!(ledger.live.load(Ordering::Relaxed), live);
        drop(program);
        drop(capability);
        drop(workspace);
        assert_eq!(ledger.live.load(Ordering::Relaxed), live);
        assert!(!clone.has_exists());
        drop(clone);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn compiled_expression_refuses_constant_copy_before_birth_and_releases_scratch() {
        use purrdf_sparql_algebra::{Expression, Function, Literal};
        let expression = Expression::FunctionCall(
            Function::Contains,
            vec![
                Expression::Literal(Literal::new_simple("x".repeat(48 * 1024))),
                Expression::Literal(Literal::new_simple("x")),
            ]
            .into(),
        );
        let base = QueryWorkspace::<Refusal>::control_bytes().unwrap();
        let (workspace, ledger, _) = account(base + 1);
        let capability = workspace.capability();
        let error = crate::vm::ExprProgram::compile_admitted(&expression, &capability).unwrap_err();
        assert!(matches!(error, EvalError::WorkspaceStopped));
        assert_eq!(workspace.take_failure().unwrap().identity, 7);
        assert_eq!(ledger.live.load(Ordering::Relaxed), base);
        drop(capability);
        drop(workspace);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn witness_clone_retains_original_arrays_and_shared_mutation_preserves_receipt() {
        use crate::property_fn::{IndexGeneration, ServiceLevel};
        let generation = IndexGeneration::Declared(Arc::from("generation-seven"));
        let service = ServiceLevel::incomplete_static("shard three is rebuilding");
        let (workspace, ledger, base) = account(65_536);
        let capability = workspace.capability();
        let mut witness = crate::RelationWitness::default();
        witness
            .try_record(
                "http://example.org/first",
                &generation,
                &service,
                &capability,
            )
            .expect("native receipt");
        let retained = ledger.live.load(Ordering::Relaxed);
        assert!(retained > base);
        let old_receipt = witness.clone();
        assert_eq!(
            ledger.live.load(Ordering::Relaxed),
            retained,
            "clone shares the original buffer and payload grants"
        );
        witness
            .try_record(
                "http://example.org/second",
                &generation,
                &ServiceLevel::Undeclared,
                &capability,
            )
            .expect("native shared mutation");
        assert_eq!(witness.len(), 2);
        assert_eq!(old_receipt.len(), 1);
        assert!(old_receipt.get("http://example.org/second").is_none());
        assert_eq!(
            old_receipt
                .get("http://example.org/first")
                .expect("original attestation")
                .incompleteness
                .first()
                .map(purrdf_lex::allocation::SharedText::as_str),
            Some("shard three is rebuilding")
        );
        drop(witness);
        assert_eq!(
            ledger.live.load(Ordering::Relaxed),
            retained,
            "the prior receipt still owns exactly its original allocations"
        );
        drop(old_receipt);
        assert_eq!(
            ledger.live.load(Ordering::Relaxed),
            base,
            "last receipt owner releases every original payload and array grant"
        );
        drop(capability);
        drop(workspace);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn native_failure_spelling_clone_retains_grant_without_factory_reentry() {
        use purrdf_lex::allocation::OwnedText;
        let (workspace, ledger, base) = account(65_536);
        let capability = workspace.capability();
        let caller = OwnedText::from("original failure");
        let native = caller
            .try_clone_with(|text| capability.authored_text(text))
            .expect("first native copy is admitted before birth");
        let retained = ledger.live.load(Ordering::Relaxed);
        assert!(retained > base);
        let copy = native
            .try_clone_with::<EvalError>(|_| panic!("native clone cannot reauthor text"))
            .expect("native owner sharing");
        assert_eq!(native, caller);
        assert_eq!(ledger.live.load(Ordering::Relaxed), retained);
        drop(native);
        drop(capability);
        drop(workspace);
        assert!(ledger.live.load(Ordering::Relaxed) > 0);
        drop(copy);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
        assert_eq!(ledger.clones.load(Ordering::Relaxed), 0);

        let (workspace, ledger, _) = account(base);
        let refused = caller
            .try_clone_with(|text| workspace.capability().authored_text(text))
            .expect_err("first native copy is refused before text allocation");
        assert!(matches!(refused, EvalError::WorkspaceStopped));
        assert_eq!(
            workspace
                .take_failure()
                .expect("original typed cause")
                .identity,
            7
        );
        assert_eq!(ledger.live.load(Ordering::Relaxed), base);
        assert_eq!(caller.as_ref(), "original failure");
        drop(workspace);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn mutable_native_trait_box_retains_concrete_allocation_and_first_refusal() {
        trait ReadByte {
            fn increment(&mut self) -> u8;
        }
        struct Payload([u8; 64]);
        impl ReadByte for Payload {
            fn increment(&mut self) -> u8 {
                self.0[0] += 1;
                self.0[0]
            }
        }
        let (workspace, ledger, base) = account(65_536);
        let capability = workspace.capability();
        let concrete = super::WorkspaceBox::new_admitted(Payload([0; 64]), &capability)
            .expect("concrete backing allocation admitted");
        let retained = ledger.live.load(Ordering::Relaxed);
        assert!(retained >= base + 64);
        let mut erased: super::WorkspaceBox<dyn ReadByte> =
            concrete.coerce(|value| -> Box<dyn ReadByte> { value });
        assert_eq!(ledger.live.load(Ordering::Relaxed), retained);
        assert_eq!(erased.increment(), 1);
        drop(capability);
        drop(workspace);
        assert!(ledger.live.load(Ordering::Relaxed) > 0);
        assert_eq!(erased.increment(), 2);
        drop(erased);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);

        let (workspace, ledger, _) = account(base);
        let result = super::WorkspaceBox::new_admitted(Payload([0; 64]), &workspace.capability());
        assert!(matches!(result, Err(EvalError::WorkspaceStopped)));
        assert_eq!(
            workspace.take_failure().expect("original refusal").identity,
            7
        );
        assert_eq!(ledger.live.load(Ordering::Relaxed), base);
        drop(workspace);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn native_witness_refusal_preserves_original_provider_failure_before_copying_iri() {
        use crate::property_fn::{IndexGeneration, ServiceLevel};
        let base = QueryWorkspace::<Refusal>::control_bytes().expect("original account layout");
        let (workspace, ledger, _) = account(base + 1);
        let mut witness = crate::RelationWitness::default();
        let refused = witness.try_record(
            "http://example.org/long-iri-must-not-be-copied",
            &IndexGeneration::Undeclared,
            &ServiceLevel::Undeclared,
            &workspace.capability(),
        );
        assert!(refused.is_err());
        assert!(witness.is_empty());
        assert_eq!(
            ledger.live.load(Ordering::Relaxed),
            base,
            "the original account is the only live allocation"
        );
        assert_eq!(
            workspace
                .take_failure()
                .expect("original typed provider refusal")
                .identity,
            7
        );
        drop(witness);
        drop(workspace);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn borrowed_value_equality_keeps_the_original_allocation_refusal() {
        let base = QueryWorkspace::<Refusal>::control_bytes().unwrap();
        let (workspace, ledger, _) = account(base);
        let value = purrdf_core::TermValue::typed_literal(
            "1".repeat(4096),
            purrdf_xsd::datatype::XSD_INTEGER,
        );
        let refusal = crate::equal_values(
            &value,
            &value,
            crate::LanguageStringEquality::Core,
            &workspace.capability(),
        );
        assert!(matches!(refusal, Err(EvalError::WorkspaceStopped)));
        assert_eq!(
            workspace
                .take_failure()
                .expect("original provider refusal")
                .identity,
            7
        );
        assert_eq!(ledger.live.load(Ordering::Relaxed), base);
        drop(workspace);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn consuming_resident_iterator_moves_spilled_cells() {
        let mut cells = Solution::<TermId>::new();
        cells.try_reserve_exact(10).expect("resident test row");
        cells.resize(10, None);
        let original_buffer = cells.as_ptr();
        let bag = RowBag::from(vec![cells]);
        let mut rows = bag.into_iter();
        let row = rows.next().expect("resident row");
        assert_eq!(
            row.as_ptr(),
            original_buffer,
            "consumption moves the original buffer"
        );
        drop(rows);
        assert_eq!(row.len(), 10);
        assert!(row.iter().all(Option::is_none));
    }

    #[test]
    fn resident_reordering_moves_each_original_spill() {
        let input: [Solution<TermId>; 4] = std::array::from_fn(|_| {
            let mut cells = Solution::new();
            cells.try_reserve_exact(10).expect("resident fixture cells");
            cells.resize(10, None);
            cells
        });
        let pointers = input.each_ref().map(purrdf_core::SmallVec::as_ptr);
        let capability = crate::WorkspaceCapability::default();
        let mut order = super::AdmittedVec::new(&capability);
        for ordinal in [2, 0, 3, 1] {
            order.push(ordinal).expect("resident permutation");
        }
        let reordered = RowBag::from(Vec::from(input))
            .ordered_admitted(order, &capability)
            .expect("row permutation");
        for (row, original) in reordered.iter().zip([2, 0, 3, 1]) {
            assert_eq!(
                row.as_ptr(),
                pointers[original],
                "permutation moves the original spill"
            );
            assert_eq!(row.len(), 10);
        }
    }

    #[test]
    fn consuming_iterator_drop_keeps_extracted_spilled_row_admitted() {
        let (workspace, ledger, base) = account(1_000_000);
        let capability = workspace.capability();
        let mut builder = RowsBuilder::<TermId>::new(&capability);
        // Cross the SmallVec inline capacity, exercising a real row-cell buffer.
        for _ in 0..2 {
            builder
                .push_cells(10, std::iter::repeat_n(None, 10))
                .expect("admitted row");
        }
        let bag = builder.finish().expect("admitted bag");
        let all_rows = ledger.live.load(Ordering::Relaxed);
        assert!(all_rows > base);
        let shared = bag.clone();
        assert_eq!(
            ledger.live.load(Ordering::Relaxed),
            all_rows,
            "bag clone shares payload"
        );
        drop(bag);
        let mut rows = shared.into_iter();
        let first = rows.next().expect("first row");
        drop(rows);
        let extracted = ledger.live.load(Ordering::Relaxed);
        assert!(extracted > base, "extracted row keeps its cell admission");
        assert!(
            extracted < all_rows,
            "other row and bag storage are released"
        );
        assert_eq!(first.len(), 10);
        assert!(first.iter().all(Option::is_none));
        let clone = first.clone();
        drop(first);
        assert_eq!(
            ledger.live.load(Ordering::Relaxed),
            extracted,
            "row clone keeps one payload"
        );
        let ranked = clone
            .with_evidence(
                crate::RowEvidence::default()
                    .with_original_rank(core::num::NonZeroU64::new(1).unwrap()),
                &capability,
            )
            .expect("both native attachment controls are admitted");
        let tracked_bytes = ledger.live.load(Ordering::Relaxed);
        assert!(tracked_bytes > extracted);
        let clone = ranked.clone();
        drop(ranked);
        assert_eq!(ledger.live.load(Ordering::Relaxed), tracked_bytes);
        assert_eq!(clone.evidence().original_rank().unwrap().get(), 1);
        drop(clone);
        assert_eq!(
            ledger.live.load(Ordering::Relaxed),
            base,
            "last row releases cell ownership"
        );
        drop(capability);
        drop(workspace);
        assert_eq!(
            ledger.live.load(Ordering::Relaxed),
            0,
            "last account releases provider reservation"
        );

        let (workspace, ledger, _) = account(base);
        let ordinary = crate::solution::RetainedRow::<TermId>::from_resident(Solution::new());
        let refused = ordinary.with_evidence(
            crate::RowEvidence::default()
                .with_original_rank(core::num::NonZeroU64::new(1).unwrap()),
            &workspace.capability(),
        );
        assert!(matches!(refused, Err(EvalError::WorkspaceStopped)));
        assert_eq!(workspace.take_failure().unwrap().identity, 7);
        assert_eq!(ledger.live.load(Ordering::Relaxed), base);
        drop(workspace);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn first_owned_refusal_moves_without_clone_and_account_stays_failed() {
        let (workspace, ledger, _) = account(4096);
        let capability = workspace.capability();
        let mut bytes = vec![7_u8];
        let mut allocation = None;
        let before = ledger.live.load(Ordering::Relaxed);
        assert!(matches!(
            capability.reserve_vec_for_append(&mut bytes, &mut allocation, usize::MAX),
            Err(EvalError::WorkspaceBoundOverflow)
        ));
        assert_eq!(bytes, [7]);
        assert!(allocation.is_none());
        assert_eq!(ledger.live.load(Ordering::Relaxed), before);
        assert!(
            !workspace.has_failed(),
            "arithmetic refusal never enters admission"
        );
        assert!(matches!(
            capability.charge(4097),
            Err(EvalError::WorkspaceStopped)
        ));
        assert!(workspace.has_failed());
        let refusal = workspace.take_failure().expect("owned first cause");
        assert_eq!(refusal.identity, 7);
        assert_eq!(
            ledger.clones.load(Ordering::Relaxed),
            0,
            "generic E was never cloned"
        );
        assert!(workspace.has_failed());
        assert!(workspace.take_failure().is_none(), "cause moves once");
        assert!(
            matches!(capability.charge(0), Err(EvalError::WorkspaceStopped)),
            "taking the cause cannot reopen a failed account"
        );
        assert_eq!(ledger.clones.load(Ordering::Relaxed), 0);
        drop(capability);
        drop(workspace);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
    }
    #[test]
    fn certainty_schema_keeps_original_grant_after_workspace_and_shallow_clone() {
        use purrdf_sparql_algebra::{GraphPattern, Variable};
        let variables: Vec<_> = (0..128)
            .map(|ordinal| Variable::new(format!("v{ordinal}")))
            .collect();
        let pattern = GraphPattern::Values {
            variables: variables.clone(),
            bindings: Vec::new(),
        };
        let (workspace, ledger, base) = account(1_000_000);
        let capability = workspace.capability();
        let bound =
            crate::property_fn_plan::collect_certainly_bound_admitted(&pattern, &capability)
                .expect("empty VALUES certainly binds each declared column");
        assert_eq!(bound.vars(), variables);
        let retained = ledger.live.load(Ordering::Relaxed);
        assert!(retained > base);
        let bound = bound
            .shared_admitted(&capability)
            .expect("publish the same original schema owner");
        assert_eq!(ledger.live.load(Ordering::Relaxed), retained);
        let kept = bound.clone();
        assert_eq!(ledger.live.load(Ordering::Relaxed), retained);
        drop(bound);
        drop(capability);
        drop(workspace);
        assert_eq!(ledger.live.load(Ordering::Relaxed), retained);
        assert!(variables.iter().all(|variable| kept.contains(variable)));
        drop(kept);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn certainty_refusal_releases_all_native_worklists_and_preserves_first_typed_cause() {
        use purrdf_sparql_algebra::{GraphPattern, Variable};
        let pattern = GraphPattern::Values {
            variables: (0..512)
                .map(|ordinal| Variable::new(format!("v{ordinal}")))
                .collect(),
            bindings: Vec::new(),
        };
        let base = QueryWorkspace::<Refusal>::control_bytes().unwrap();
        for extra in [0, 1, 128, 512] {
            let (workspace, ledger, _) = account(base + extra);
            let capability = workspace.capability();
            assert!(matches!(
                crate::property_fn_plan::collect_certainly_bound_admitted(&pattern, &capability),
                Err(EvalError::WorkspaceStopped)
            ));
            assert_eq!(
                ledger.live.load(Ordering::Relaxed),
                base,
                "every partial owner is released"
            );
            let cause = workspace
                .take_failure()
                .expect("first original reservation failure");
            assert_eq!(cause.identity, 7);
            assert_eq!(ledger.clones.load(Ordering::Relaxed), 0);
            assert!(matches!(
                crate::property_fn_plan::collect_certainly_bound_admitted(&pattern, &capability),
                Err(EvalError::WorkspaceStopped)
            ));
            assert!(workspace.take_failure().is_none());
            drop(capability);
            drop(workspace);
            assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
        }
    }

    #[test]
    fn certainty_lateral_context_and_filter_requirements_use_original_admitted_home() {
        use purrdf_sparql_algebra::{Child, Expression, GraphPattern, Variable};
        let driver = Variable::new("driver");
        let output = Variable::new("output");
        let required = Variable::new("required");
        let pattern = GraphPattern::Lateral {
            left: Child::new(GraphPattern::Values {
                variables: vec![driver.clone()],
                bindings: Vec::new(),
            }),
            right: Child::new(GraphPattern::Filter {
                inner: Child::new(GraphPattern::Extend {
                    inner: Child::new(GraphPattern::empty_bgp()),
                    variable: output.clone(),
                    expression: Expression::Variable(driver.clone()),
                }),
                expr: Expression::Bound(required.clone()),
            }),
        };
        let (workspace, ledger, base) = account(1_000_000);
        let capability = workspace.capability();
        let bound =
            crate::property_fn_plan::collect_certainly_bound_admitted(&pattern, &capability)
                .unwrap();
        assert_eq!(bound.len(), 3);
        assert!(bound.contains(&driver) && bound.contains(&output) && bound.contains(&required));
        drop(bound);
        assert_eq!(
            ledger.live.load(Ordering::Relaxed),
            base,
            "context and expression scratch is gone"
        );
        drop(capability);
        drop(workspace);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
    }
    fn native_grounding_input(depth: usize) -> purrdf_core::TermValue {
        use purrdf_core::{BlankScope, TermBox, TermValue};
        let mut term = TermValue::Blank {
            label: "purrdfesc7_δ space".to_owned(),
            scope: BlankScope(41),
        };
        for _ in 0..depth {
            term = TermValue::Triple {
                s: TermBox::new(TermValue::iri("http://example.org/subject")),
                p: TermBox::new(TermValue::iri("http://example.org/predicate")),
                o: TermBox::new(term),
            };
        }
        term
    }

    #[test]
    fn ground_owner_keeps_original_boxes_and_lexical_leaves_after_workspace() {
        let input = native_grounding_input(8);
        let (workspace, ledger, base) = account(1_000_000);
        let capability = workspace.capability();
        let grounded = crate::substitute::ground_term_from_value_admitted(&input, &capability)
            .expect("all native ground shapes admitted");
        assert!(
            grounded
                .allocation
                .as_ref()
                .is_some_and(super::WorkspaceAllocation::is_bounded)
        );
        let retained = ledger.live.load(Ordering::Relaxed);
        assert!(retained > base);
        drop(input);
        drop(capability);
        drop(workspace);
        assert_eq!(ledger.live.load(Ordering::Relaxed), retained);
        assert!(matches!(
            &grounded.term,
            purrdf_sparql_algebra::GroundTerm::Triple(_)
        ));
        drop(grounded);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
        assert_eq!(ledger.clones.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn ground_and_paired_clone_join_enclosing_original_memory_without_owner_array() {
        use purrdf_lex::allocation::Memory;
        use purrdf_sparql_algebra::GroundTriple;
        let input = native_grounding_input(8);
        let (workspace, ledger, base) = account(1_000_000);
        let capability = workspace.capability();
        let mut frame = super::LexicalFrame::new(&capability);
        let (text, ground, clone) = {
            let mut memory = Memory::new(&mut frame);
            let text = memory.string("original authored query payload").unwrap();
            let initial = memory.admitted_bytes();
            let ground =
                crate::substitute::ground_term_from_value_with_memory(&input, &mut memory).unwrap();
            assert_eq!(
                memory.admitted_bytes(),
                initial + 8 * size_of::<GroundTriple>()
            );
            let clone = crate::substitute::clone_ground_with_memory(&ground, &mut memory).unwrap();
            assert_eq!(
                memory.admitted_bytes(),
                initial + 16 * size_of::<GroundTriple>()
            );
            (text, ground, clone)
        };
        let original = (text, ground, clone, frame.into_allocation());
        assert!(ledger.live.load(Ordering::Relaxed) > base);
        drop(capability);
        drop(workspace);
        assert!(ledger.live.load(Ordering::Relaxed) > 0);
        drop(original);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn grounding_refusal_destroys_partial_children_and_moves_first_cause_once() {
        let input = native_grounding_input(128);
        let base = QueryWorkspace::<Refusal>::control_bytes().unwrap();
        for extra in [0, 1, 128, 1024, 4096] {
            let (workspace, ledger, _) = account(base + extra);
            let capability = workspace.capability();
            assert!(matches!(
                crate::substitute::ground_term_from_value_admitted(&input, &capability),
                Err(crate::substitute::GroundFailure::Operational(
                    EvalError::WorkspaceStopped
                ))
            ));
            assert_eq!(ledger.live.load(Ordering::Relaxed), base);
            let cause = workspace.take_failure().expect("original admission cause");
            assert_eq!(cause.identity, 7);
            assert_eq!(ledger.clones.load(Ordering::Relaxed), 0);
            assert!(workspace.take_failure().is_none());
            drop(capability);
            drop(workspace);
            assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
        }
    }

    #[test]
    fn native_text_publication_shares_original_buffer_and_survives_enclosing_frame() {
        use purrdf_lex::allocation::Memory;
        let (workspace, ledger, base) = account(1_000_000);
        let capability = workspace.capability();
        let mut frame = super::LexicalFrame::new(&capability);
        let text = {
            let mut memory = Memory::new(&mut frame);
            memory.string("the original native UTF-8 payload").unwrap()
        };
        let pointer = text.as_ptr();
        let mut text = Some(text);
        let published = frame.finish_text(&mut text).unwrap();
        assert!(text.is_none());
        assert_eq!(published.as_str().as_ptr(), pointer);
        let kept = published.clone();
        drop(published);
        let retained = ledger.live.load(Ordering::Relaxed);
        assert!(retained > base);
        drop(frame);
        drop(capability);
        drop(workspace);
        assert_eq!(ledger.live.load(Ordering::Relaxed), retained);
        assert_eq!(kept.as_str(), "the original native UTF-8 payload");
        drop(kept);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn grounding_first_predicate_refusal_precedes_unvisited_bad_object() {
        use purrdf_core::{TermBox, TermValue};
        let value = TermValue::Triple {
            s: TermBox::new(native_grounding_input(8)),
            p: TermBox::new(TermValue::simple_literal("not an IRI")),
            o: TermBox::new(TermValue::iri("relative-object")),
        };
        let (workspace, ledger, base) = account(1_000_000);
        let capability = workspace.capability();
        let failure =
            crate::substitute::ground_term_from_value_admitted(&value, &capability).unwrap_err();
        let crate::substitute::GroundFailure::Diagnostic(diagnostic) = failure else {
            panic!("an admitted non-IRI predicate remains a lexical diagnostic")
        };
        assert!(
            diagnostic
                .diagnostic()
                .to_string()
                .contains("a quoted-triple predicate must be an IRI")
        );
        assert!(!workspace.has_failed());
        drop(diagnostic);
        assert_eq!(ledger.live.load(Ordering::Relaxed), base);
        drop(capability);
        drop(workspace);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn native_text_control_refusal_keeps_original_string_before_extraction() {
        use purrdf_lex::allocation::Memory;
        const TEXT: &str = "the original native UTF-8 payload";
        let base = QueryWorkspace::<Refusal>::control_bytes().unwrap();
        let limit = base
            + u64::try_from(TEXT.len() + size_of::<super::WorkspaceCharge<Refusal>>()).unwrap();
        let (workspace, ledger, _) = account(limit);
        let capability = workspace.capability();
        let mut frame = super::LexicalFrame::new(&capability);
        let text = {
            let mut memory = Memory::new(&mut frame);
            memory
                .string(TEXT)
                .expect("the actual string fits before its shared header")
        };
        let pointer = text.as_ptr();
        let mut text = Some(text);
        assert!(matches!(
            frame.finish_text(&mut text),
            Err(EvalError::WorkspaceStopped)
        ));
        assert_eq!(text.as_ref().unwrap().as_ptr(), pointer);
        assert_eq!(text.as_deref(), Some(TEXT));
        let cause = workspace
            .take_failure()
            .expect("original header admission refusal");
        assert_eq!(cause.identity, 7);
        assert_eq!(ledger.clones.load(Ordering::Relaxed), 0);
        drop(text);
        drop(frame);
        drop(capability);
        drop(workspace);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
    }

    /// Track rendering separately from the refusal stored in accounting fixtures.
    #[derive(Debug, Clone)]
    struct PointReadRefusal {
        cause: Refusal,
        formats: Arc<AtomicUsize>,
    }

    impl std::fmt::Display for PointReadRefusal {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            self.formats.fetch_add(1, Ordering::Relaxed);
            self.cause.fmt(formatter)
        }
    }

    impl std::error::Error for PointReadRefusal {}

    impl thin_rust_error::StructuredError for PointReadRefusal {
        fn visit<'error>(&'error self, visitor: &mut dyn thin_rust_error::ErrorVisitor<'error>) {
            self.cause.visit(visitor);
        }
    }

    /// Deliberately non-latching backing failure: the engine must retain the
    /// original typed cause without cloning or formatting it.
    struct GroundFaultView<'a, F> {
        inner: &'a purrdf_core::RdfDataset,
        failed_id: TermId,
        failure: F,
    }

    impl<E, F> purrdf_core::DatasetView for GroundFaultView<'_, F>
    where
        E: std::error::Error + Clone + Send + Sync + 'static + thin_rust_error::StructuredError,
        F: Fn() -> E,
    {
        type Id = TermId;
        type ReadError = E;
        fn visit_read_error<'error>(
            error: &'error Self::ReadError,
            visitor: &mut dyn thin_rust_error::ErrorVisitor<'error>,
        ) {
            thin_rust_error::StructuredError::visit(error, visitor);
        }
        type TermGuard<'a>
            = purrdf_core::TermRef<'a>
        where
            Self: 'a;
        type ProbePlan = purrdf_core::QuadProbePlan;

        fn quads(&self) -> impl Iterator<Item = purrdf_core::QuadIds> + '_ {
            purrdf_core::DatasetView::quads(self.inner)
        }
        fn resolve(&self, id: TermId) -> Result<Self::TermGuard<'_>, E> {
            if id == self.failed_id {
                Err((self.failure)())
            } else {
                Ok(self.inner.resolve(id))
            }
        }
        fn term_id_by_value(&self, value: &purrdf_core::TermValue) -> Result<Option<TermId>, E> {
            Ok(self.inner.term_id_by_value(value))
        }
        fn capabilities(&self) -> purrdf_core::RdfStoreCapabilities {
            purrdf_core::DatasetView::capabilities(self.inner)
        }
        fn probe_plan(
            &self,
            s: bool,
            p: bool,
            o: bool,
            g: purrdf_core::GraphMatch,
        ) -> Self::ProbePlan {
            purrdf_core::DatasetView::probe_plan(self.inner, s, p, o, g)
        }
        fn quads_for_pattern_with_plan(
            &self,
            plan: &Self::ProbePlan,
            s: Option<TermId>,
            p: Option<TermId>,
            o: Option<TermId>,
            g: purrdf_core::GraphMatch,
        ) -> impl Iterator<Item = purrdf_core::QuadIds> + '_ {
            purrdf_core::DatasetView::quads_for_pattern_with_plan(self.inner, plan, s, p, o, g)
        }
        fn term_count(&self) -> u64 {
            purrdf_core::DatasetView::term_count(self.inner)
        }
    }

    impl<E, F> purrdf_core::FallibleDatasetView for GroundFaultView<'_, F>
    where
        Self: purrdf_core::DatasetView<ReadError = E>,
        E: std::error::Error + Clone + Send + Sync + 'static,
    {
        type Error = E;
        type Evidence = ();

        fn operation_status(&self) -> purrdf_core::ViewOperationStatus<E, ()> {
            // This fixture reports point-read failures directly, without latching.
            purrdf_core::ViewOperationStatus::Ready { evidence: () }
        }
    }

    #[test]
    fn unbounded_fallible_evidence_keeps_non_latching_source_errors() {
        struct Closed;
        impl crate::EvidenceSource<TermId> for Closed {
            fn claim(
                &self,
                _: &purrdf_core::QuadIds,
            ) -> Result<Option<&purrdf_core::evidence::EvidenceRecord>, EvalError> {
                Ok(None)
            }
            fn scope(&self, _: purrdf_core::GraphMatch) -> Result<crate::EvidenceScope, EvalError> {
                Ok(crate::EvidenceScope {
                    completeness: purrdf_core::evidence::SearchCompleteness::Complete,
                    closure_declared: true,
                    missing_reason: None,
                })
            }
            fn reason(
                &self,
                _: purrdf_core::evidence::ReasonId,
            ) -> Result<Option<purrdf_core::evidence::ReasonDescription<'_>>, EvalError>
            {
                Ok(None)
            }
        }
        fn refused<R>(result: crate::FallibleScopedResult<R, PointReadRefusal, ()>) {
            match result {
                Err(crate::FallibleSparqlError::Operational {
                    error,
                    evidence: (),
                }) => assert_eq!(error.cause.identity, 41),
                Err(error) => panic!("the original read error became a query refusal: {error:?}"),
                Ok(_) => panic!("a non-latching read error cannot publish success"),
            }
        }
        let mut builder = purrdf_core::RdfDatasetBuilder::new();
        let subject = builder.intern_iri("http://example.org/s").unwrap();
        let predicate = builder.intern_iri("http://example.org/p").unwrap();
        let object = builder
            .intern_literal(purrdf_core::RdfLiteral::simple("original value"))
            .unwrap();
        builder.push_quad(subject, predicate, object, None).unwrap();
        let dataset = builder.freeze().unwrap();
        let clones = Arc::new(AtomicUsize::new(0));
        let formats = Arc::new(AtomicUsize::new(0));
        let view = GroundFaultView {
            inner: &dataset,
            failed_id: object,
            failure: || PointReadRefusal {
                cause: Refusal {
                    identity: 41,
                    clones: clones.clone(),
                },
                formats: formats.clone(),
            },
        };
        assert!(purrdf_core::DatasetView::storage_live_budget(&view).is_none());
        let engine = crate::NativeSparqlEngine::new();
        let query = "SELECT (STR(?o) AS ?value) WHERE { ?s <http://example.org/p> ?o }";
        let request = crate::InternedRequest {
            query,
            base_iri: None,
            substitutions: &[],
        };
        let answer = purrdf_core::evidence::AnswerRequest {
            tier: purrdf_core::evidence::AnswerTier::Summary,
            question: None,
            standpoint: purrdf_core::evidence::StandpointKey::Unscoped,
            input_completeness: purrdf_core::evidence::SearchCompleteness::Complete,
            closure_declared: true,
        };
        refused(engine.query_interned_evidence_fallible_view(
            &view,
            request,
            &crate::QueryOptions::EMPTY,
            &Closed,
            |_| 7,
        ));
        refused(engine.query_evidence_status_fallible_view(
            &view,
            request,
            &crate::QueryOptions::EMPTY,
            &Closed,
            answer,
            |_, _| 7,
        ));
        refused(engine.query_evidence_answer_fallible_view(
            &view,
            request,
            &crate::QueryOptions::EMPTY,
            &Closed,
            answer,
            |_, _, _| 7,
        ));
        let mut execution = engine
            .prepare_execution(query, None, &[], &crate::QueryOptions::EMPTY)
            .unwrap();
        refused(engine.execute_witnessed_evidence_fallible(
            &mut execution,
            &view,
            &crate::QueryOptions::EMPTY,
            &Closed,
            |_| 7,
        ));

        let projected = "SELECT ?s ?o ?missing WHERE { ?s <http://example.org/p> ?o }";
        for governed in [false, true] {
            let read = crate::with_fallible_read(&view, |operation| {
                let capability = operation.capability();
                let mut execution = engine
                    .prepare_execution_admitted(
                        projected,
                        None,
                        &[],
                        &crate::QueryOptions::EMPTY,
                        &capability,
                    )
                    .expect("prepare a projected point read");
                let visited = std::cell::Cell::new(false);
                let visit = |outcome: crate::InternedOutcome<'_, '_, GroundFaultView<'_, _>>| {
                    let crate::InternedOutcome::Solutions(solutions) = outcome else {
                        panic!("expected a projected SELECT row");
                    };
                    let row = solutions.rows().first().expect("projected row");
                    let valid = solutions
                        .try_cell_owned_in_read(row, 0, &capability, &operation)
                        .expect("adjacent subject remains readable")
                        .expect("subject is bound");
                    assert_eq!(
                        &*valid,
                        &purrdf_core::TermValue::iri("http://example.org/s")
                    );
                    assert!(
                        solutions
                            .try_cell_owned_in_read(row, 2, &capability, &operation)
                            .expect("unbound result does not read the source")
                            .is_none()
                    );
                    let expected = purrdf_core::TermValue::iri("http://example.org/s");
                    assert_eq!(
                        solutions.try_cell_typed(row, 0).unwrap(),
                        Some(expected.clone())
                    );
                    let owned = solutions
                        .try_cell_owned_typed(row, 0, &capability)
                        .unwrap()
                        .unwrap();
                    assert_eq!(&*owned, &expected);
                    let base = QueryWorkspace::<Refusal>::control_bytes().unwrap();
                    let (full, ledger, _) = account(base);
                    let full_capability = full.capability();
                    let formats_before = formats.load(Ordering::Relaxed);
                    let value_failure = solutions
                        .try_cell_typed(row, 1)
                        .expect_err("typed cell read reports the point fault");
                    let owned_failure = solutions
                        .try_cell_owned_typed(row, 1, &full_capability)
                        .expect_err("a full account does not hide the original point fault");
                    for failure in [&value_failure, &owned_failure] {
                        use purrdf_testkit::error_capture::Capture;
                        use thin_rust_error::ErrorValue;
                        let capture = Capture::read(failure);
                        assert_eq!(capture.code, "sparql-point-read-lookup");
                        let lookup = capture.child("cause");
                        assert_eq!(lookup.code, "term-lookup-read");
                        assert!(matches!(
                            lookup.child("cause").field("identity"),
                            ErrorValue::Unsigned(41)
                        ));
                        let mut cause: &(dyn std::error::Error + 'static) = failure;
                        while let Some(next) = cause.source() {
                            cause = next;
                        }
                        assert_eq!(
                            cause
                                .downcast_ref::<PointReadRefusal>()
                                .expect("original provider error")
                                .cause
                                .identity,
                            41
                        );
                    }
                    assert_eq!(
                        formats.load(Ordering::Relaxed),
                        formats_before,
                        "retaining and inspecting point-read failures does not render them"
                    );
                    for failure in [&value_failure, &owned_failure] {
                        let before_display = formats.load(Ordering::Relaxed);
                        assert_eq!(
                            failure.to_string(),
                            "dataset read failed: non-latching reservation refusal"
                        );
                        assert!(formats.load(Ordering::Relaxed) > before_display);
                    }
                    assert!(matches!(
                        solutions.try_cell_owned(row, 1, &full_capability),
                        Err(EvalError::SourceRead(_))
                    ));
                    assert_eq!(ledger.live.load(Ordering::Relaxed), base);
                    assert!(!full.has_failed());
                    let storage_failure = solutions
                        .try_cell_owned_typed(row, 0, &full_capability)
                        .expect_err("the valid cell still needs a payload grant");
                    assert!(matches!(
                        std::error::Error::source(&storage_failure)
                            .and_then(|cause| cause.downcast_ref::<EvalError>()),
                        Some(EvalError::WorkspaceStopped)
                    ));
                    assert_eq!(full.take_failure().unwrap().identity, 7);
                    assert!(matches!(
                        solutions.try_cell_owned_in_read(row, 1, &capability, &operation),
                        Err(EvalError::WorkspaceStopped)
                    ));
                    visited.set(true);
                };
                if governed {
                    drop(engine.execute_read_governed_admitted(
                        &mut execution,
                        &view,
                        &crate::QueryOptions::EMPTY,
                        &crate::QueryGovernors::UNBOUNDED,
                        &operation,
                        visit,
                    ));
                } else {
                    drop(engine.execute_read_witnessed_admitted(
                        &mut execution,
                        &view,
                        &crate::QueryOptions::EMPTY,
                        Some(&Closed),
                        &operation,
                        visit,
                    ));
                }
                assert!(
                    visited.get(),
                    "the original fault occurs during the cell read"
                );
                std::future::ready(())
            });
            let mut context = std::task::Context::from_waker(std::task::Waker::noop());
            let std::task::Poll::Ready(result) = Future::poll(std::pin::pin!(read), &mut context)
            else {
                panic!("the synchronous point-read provider has no pending work");
            };
            refused(result);
        }
        assert_eq!(
            clones.load(Ordering::Relaxed),
            0,
            "the original point-read cause moves without cloning"
        );
        assert!(matches!(
            purrdf_core::FallibleDatasetView::operation_status(&view),
            purrdf_core::ViewOperationStatus::Ready { .. }
        ));
    }

    #[test]
    fn borrowed_id_grounding_moves_exact_source_cause_and_releases_partial_triple() {
        use purrdf_core::{RdfDatasetBuilder, RdfLiteral};
        let mut builder = RdfDatasetBuilder::new();
        let subject = builder.intern_iri("http://example.org/s").unwrap();
        let predicate = builder.intern_iri("http://example.org/p").unwrap();
        let object = builder.intern_iri("http://example.org/o").unwrap();
        let datatype = builder
            .intern_iri(purrdf_xsd::datatype::XSD_STRING)
            .unwrap();
        let literal = builder
            .intern_literal(RdfLiteral::simple("literal"))
            .unwrap();
        // RDF 1.2 nests a triple term in OBJECT, never in subject. Resolution
        // still completes outer and nested subject/predicate leaves before the
        // literal's datatype read fails under the same original source cause.
        let nested_object = builder.intern_triple(subject, predicate, literal).unwrap();
        let root = builder
            .intern_triple(object, predicate, nested_object)
            .unwrap();
        builder.push_quad(subject, predicate, root, None).unwrap();
        let dataset = builder.freeze().expect("a valid shallow dataset");
        let (workspace, ledger, base) = account(1_000_000);
        let capability = workspace.capability();
        let view = GroundFaultView {
            inner: dataset.as_ref(),
            failed_id: datatype,
            failure: || Refusal {
                identity: 41,
                clones: ledger.clones.clone(),
            },
        };
        let failure =
            crate::substitute::ground_term_from_id_admitted(&view, root, &capability, |cause| {
                crate::substitute::GroundFailure::Operational(workspace.source_error(cause))
            });
        assert!(matches!(
            failure,
            Err(crate::substitute::GroundFailure::Operational(
                EvalError::WorkspaceStopped
            ))
        ));
        assert_eq!(ledger.live.load(Ordering::Relaxed), base);
        let cause = workspace
            .take_failure()
            .expect("original source cause moves once");
        assert_eq!(cause.identity, 41);
        assert_eq!(ledger.clones.load(Ordering::Relaxed), 0);
        assert!(workspace.take_failure().is_none());
        drop(capability);
        drop(workspace);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn native_prebinding_all_four_forms_keep_original_ast_admission_until_drop() {
        use purrdf_sparql_algebra::SparqlParser;
        let queries = [
            "SELECT ?this WHERE { ?this <http://example.org/p> ?o OPTIONAL { ?this <http://example.org/q> ?v } }",
            "ASK { ?this <http://example.org/p> ?o FILTER(EXISTS { ?this <http://example.org/q> ?v MINUS { ?v <http://example.org/r> ?this } }) }",
            "CONSTRUCT { ?this <http://example.org/p> ?o } WHERE { { SELECT ?o WHERE { ?this <http://example.org/p> ?o } } }",
            "DESCRIBE ?this WHERE { ?this <http://example.org/p> ?o }",
        ];
        for text in queries {
            // The authored fixture and its input value are caller-owned, outside the
            // fresh query workspace. The native AST copy itself uses original Memory.
            let parsed = SparqlParser::new()
                .with_prebound_variables(["this"])
                .parse_query(text)
                .expect("original query form");
            let values = [(
                "this".to_owned(),
                purrdf_core::TermValue::Blank {
                    label: "focus".to_owned(),
                    scope: purrdf_core::BlankScope::DEFAULT,
                },
            )];
            let (workspace, ledger, base) = account(u64::MAX);
            let capability = workspace.capability();
            let mut parse_frame = super::LexicalFrame::new(&capability);
            let (query, original) = {
                let mut memory = purrdf_lex::allocation::Memory::new(&mut parse_frame);
                let query = parsed
                    .clone_with_memory(&mut memory)
                    .expect("native owned AST copy");
                (query, memory.admitted_bytes())
            };
            assert!(original > 0);
            let live_before_adoption = ledger.live.load(Ordering::Relaxed);
            let original_allocation = parse_frame.into_allocation().expect("original query grant");
            let mut frame =
                super::LexicalFrame::from_allocation(&capability, original_allocation, original);
            assert_eq!(
                ledger.live.load(Ordering::Relaxed),
                live_before_adoption,
                "adoption neither recharges nor resets the live AST"
            );
            let rewritten = {
                let mut memory = purrdf_lex::allocation::Memory::resume(&mut frame, original);
                let query = crate::substitute::apply_shacl_prebinding_with_memory(
                    query,
                    crate::substitute::Prebindings::Owned(&values),
                    &mut memory,
                )
                .expect("complete native prebinding");
                assert!(memory.admitted_bytes() >= original);
                query
            };
            assert!(ledger.live.load(Ordering::Relaxed) > base);
            drop(rewritten);
            // The explicit ordered query publication still owns the original frame
            // until payload destruction completes; dropping the frame then frees it.
            drop(frame);
            drop(capability);
            drop(workspace);
            assert_eq!(ledger.live.load(Ordering::Relaxed), 0, "form {text}");
            assert_eq!(ledger.clones.load(Ordering::Relaxed), 0);
        }
    }

    #[test]
    fn native_prebinding_first_buffer_refusal_keeps_exact_original_cause() {
        let parsed = purrdf_sparql_algebra::SparqlParser::new()
            .parse_query("ASK {}")
            .expect("caller-owned fixture query");
        let values = [(
            "this".to_owned(),
            purrdf_core::TermValue::Iri("http://example.org/focus".to_owned()),
        )];
        let base = QueryWorkspace::<Refusal>::control_bytes().expect("account layout");
        let (workspace, ledger, _) = account(base);
        let capability = workspace.capability();
        let mut frame = super::LexicalFrame::new(&capability);
        let failure = {
            let mut memory = purrdf_lex::allocation::Memory::new(&mut frame);
            crate::substitute::apply_shacl_prebinding_with_memory(
                parsed,
                crate::substitute::Prebindings::Owned(&values),
                &mut memory,
            )
            .expect_err("the first nonempty probe backing array is refused")
        };
        assert!(matches!(
            failure,
            crate::substitute::GroundFailure::Operational(EvalError::WorkspaceStopped)
        ));
        let cause = workspace
            .take_failure()
            .expect("original non-latching cause retained");
        assert_eq!(cause.identity, 7);
        assert_eq!(ledger.clones.load(Ordering::Relaxed), 0);
        assert!(workspace.take_failure().is_none());
        drop(cause);
        drop(frame);
        drop(capability);
        drop(workspace);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn prepared_native_probe_reuse_keeps_spelling_and_clears_refused_cells() {
        let parameters = [purrdf_sparql_algebra::Variable::new("this")];
        let mut values = [Some(crate::substitute::ParameterValue::Value(
            purrdf_core::TermValue::Iri("http://example.org/focus".to_owned()),
        ))];
        let (workspace, ledger, base) = account(u64::MAX);
        let capability = workspace.capability();
        let mut probes = crate::substitute::PreparedProbes::default();
        crate::substitute::build_prepared_probes(
            &mut probes,
            crate::substitute::Prebindings::Paired(&parameters, &values),
            &capability,
        )
        .expect("first native probe");
        let spelling = match &probes.entries()[0].1 {
            purrdf_sparql_algebra::GroundTerm::NamedNode(node) => node.as_str().as_ptr(),
            _ => unreachable!("IRI input"),
        };
        let live = ledger.live.load(Ordering::Relaxed);
        crate::substitute::build_prepared_probes(
            &mut probes,
            crate::substitute::Prebindings::Paired(&parameters, &values),
            &capability,
        )
        .expect("reuse unchanged validated spelling");
        let after = match &probes.entries()[0].1 {
            purrdf_sparql_algebra::GroundTerm::NamedNode(node) => node.as_str().as_ptr(),
            _ => unreachable!("IRI input"),
        };
        assert_eq!(after, spelling);
        assert_eq!(ledger.live.load(Ordering::Relaxed), live);
        values[0] = Some(crate::substitute::ParameterValue::Value(
            purrdf_core::TermValue::Iri("relative".to_owned()),
        ));
        let failure = crate::substitute::build_prepared_probes(
            &mut probes,
            crate::substitute::Prebindings::Paired(&parameters, &values),
            &capability,
        )
        .expect_err("relative IRI keeps the native lexical refusal");
        assert!(matches!(
            failure,
            crate::substitute::GroundFailure::Diagnostic(_)
        ));
        assert!(
            probes.entries().is_empty(),
            "no previous run's term survives refusal"
        );
        drop(failure);
        assert_eq!(
            ledger.live.load(Ordering::Relaxed),
            base,
            "bounded lexical refusal frees cells and both retained metadata arrays"
        );
        crate::substitute::build_prepared_probes(
            &mut probes,
            crate::substitute::Prebindings::Paired(&parameters, &values),
            &capability,
        )
        .expect_err("a repeated lexical refusal retains no hypothetical reuse allocation");
        assert_eq!(ledger.live.load(Ordering::Relaxed), base);
        drop(probes);
        drop(capability);
        drop(workspace);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
        assert_eq!(ledger.clones.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn resident_prepared_probe_lexical_refusal_preserves_original_buffer_reuse() {
        let parameters = [purrdf_sparql_algebra::Variable::new("this")];
        let mut values = [Some(crate::substitute::ParameterValue::Value(
            purrdf_core::TermValue::Iri("http://example.org/focus".to_owned()),
        ))];
        let capability = super::WorkspaceCapability::resident();
        let mut probes = crate::substitute::PreparedProbes::default();
        crate::substitute::build_prepared_probes(
            &mut probes,
            crate::substitute::Prebindings::Paired(&parameters, &values),
            &capability,
        )
        .expect("resident first probe");
        let buffer = probes.entries().as_ptr();
        values[0] = Some(crate::substitute::ParameterValue::Value(
            purrdf_core::TermValue::Iri("relative".to_owned()),
        ));
        let failure = crate::substitute::build_prepared_probes(
            &mut probes,
            crate::substitute::Prebindings::Paired(&parameters, &values),
            &capability,
        )
        .expect_err("resident native lexical refusal");
        assert!(matches!(
            failure,
            crate::substitute::GroundFailure::Diagnostic(_)
        ));
        assert_eq!(probes.entries(), []);
        drop(failure);
        values[0] = Some(crate::substitute::ParameterValue::Value(
            purrdf_core::TermValue::Iri("http://example.org/focus".to_owned()),
        ));
        crate::substitute::build_prepared_probes(
            &mut probes,
            crate::substitute::Prebindings::Paired(&parameters, &values),
            &capability,
        )
        .expect("resident buffer reused after failure");
        assert_eq!(probes.entries().as_ptr(), buffer);
    }

    #[test]
    fn native_assignment_identity_overflow_is_typed_before_name_construction() {
        use purrdf_sparql_algebra::{Child, Expression, GraphPattern, Query, Variable};
        let mut query = purrdf_sparql_algebra::SparqlParser::new()
            .parse_query("ASK {}")
            .expect("caller-owned query shell");
        let Query::Ask { pattern, .. } = &mut query else {
            unreachable!("ASK parsed")
        };
        *pattern = GraphPattern::Extend {
            inner: Child::new(GraphPattern::Extend {
                inner: Child::new(GraphPattern::empty_bgp()),
                variable: Variable::new(format!("__purrdf_assigned_{}_source", usize::MAX)),
                expression: Expression::Variable(Variable::new("ordinary")),
            }),
            variable: Variable::new("this"),
            expression: Expression::Variable(Variable::new("ordinary")),
        };
        let (workspace, ledger, _) = account(u64::MAX);
        let capability = workspace.capability();
        let mut frame = super::LexicalFrame::new(&capability);
        let failure = {
            let mut memory = purrdf_lex::allocation::Memory::new(&mut frame);
            crate::substitute::join_assignments_with_prebinding_with_memory(
                &mut query,
                &["this"],
                &mut memory,
            )
            .expect_err("native fresh-name counter cannot wrap")
        };
        assert!(matches!(
            failure,
            crate::substitute::GroundFailure::Operational(EvalError::WorkspaceBoundOverflow)
        ));
        assert!(
            workspace.take_failure().is_none(),
            "logical overflow is distinct from reservation refusal"
        );
        drop(query);
        drop(frame);
        drop(capability);
        drop(workspace);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn native_soundness_analysis_keeps_original_immutable_owners_after_context_drop() {
        use crate::governor::soundness::{
            NodeAnalysisTable, RowCollisionIntro, analyze_pattern_admitted,
            exists_row_collision_admitted, probe_admissible_admitted,
        };
        use purrdf_sparql_algebra::{Query, SparqlParser, Variable};
        let query = SparqlParser::new()
            .parse_query("ASK { ?s <http://example.org/p> ?o BIND(?o AS ?v) FILTER(BOUND(?s)) }")
            .expect("caller-owned soundness fixture");
        let Query::Ask { pattern, .. } = &query else {
            unreachable!("ASK fixture");
        };
        let (workspace, ledger, base) = account(u64::MAX);
        let capability = workspace.capability();
        let mut table = NodeAnalysisTable::default();
        let root = analyze_pattern_admitted(pattern, &mut table, &capability)
            .expect("native complete synthesis");
        assert_eq!(root.free_vars.len(), 3);
        assert_eq!(root.certainly_bound.len(), 3);
        for name in ["s", "o", "v"] {
            assert!(root.free_vars.contains(&Variable::new(name)));
            assert!(root.certainly_bound.contains(&Variable::new(name)));
        }
        assert!(!root.has_stateful_builtin);
        assert!(!root.can_hard_error);
        let schema = crate::VarSchema::from_vars_admitted([Variable::new("s")], &capability)
            .expect("original outer-schema owner");
        assert!(
            probe_admissible_admitted(pattern, &table, &schema, &capability).expect("native probe")
        );
        assert!(
            exists_row_collision_admitted(pattern, &schema, &capability)
                .expect("native fresh-target walk")
                .is_none()
        );
        let bound = crate::VarSchema::from_vars_admitted([Variable::new("v")], &capability)
            .expect("actual row scope");
        let collision =
            exists_row_collision_admitted(pattern, &bound, &capability).expect("native collision");
        assert_eq!(
            collision.map(|(variable, intro)| (variable.as_str(), intro)),
            Some(("v", RowCollisionIntro::Bind))
        );
        let live = ledger.live.load(Ordering::Relaxed);
        assert!(live > base);
        let copy = root.clone();
        assert_eq!(
            ledger.live.load(Ordering::Relaxed),
            live,
            "immutable analyses share their original schema allocations"
        );
        drop(schema);
        drop(bound);
        drop(capability);
        drop(workspace);
        assert!(ledger.live.load(Ordering::Relaxed) > 0);
        drop(table);
        drop(root);
        assert!(
            ledger.live.load(Ordering::Relaxed) > 0,
            "the extracted shallow analysis still owns the original grants"
        );
        drop(copy);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
        assert_eq!(ledger.clones.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn native_cap_plan_and_spilled_edges_keep_original_grants_until_payload_drop() {
        use crate::governor::soundness::{child_edges_admitted, plan_cap_pushdown_admitted};
        use purrdf_sparql_algebra::{Query, SparqlParser};
        let query = SparqlParser::new().parse_query(
            "ASK { { ?s <http://example.org/p> ?o } UNION { ?s <http://example.org/q> ?o } UNION { ?s <http://example.org/r> ?o } UNION { ?s <http://example.org/t> ?o } UNION { ?s <http://example.org/u> ?o } UNION { ?s <http://example.org/v> ?o } }",
        ).expect("caller-owned wide UNION");
        let Query::Ask { pattern, .. } = &query else {
            unreachable!("ASK fixture");
        };
        let (workspace, ledger, base) = account(u64::MAX);
        let capability = workspace.capability();
        let edges =
            child_edges_admitted(pattern, &capability).expect("actual classified edge spill");
        let pushdown =
            plan_cap_pushdown_admitted(pattern, Some(3), &capability).expect("native pushdown");
        assert_eq!(pushdown.ceiling_of(pattern), Some(3));
        assert!(ledger.live.load(Ordering::Relaxed) > base);
        drop(capability);
        drop(workspace);
        drop(pushdown);
        assert!(
            ledger.live.load(Ordering::Relaxed) > 0,
            "the wide edge payload retains the original spill admission"
        );
        drop(edges);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn native_soundness_refusal_is_typed_and_shallow_edges_need_no_heap() {
        use crate::governor::soundness::{
            NodeAnalysisTable, analyze_pattern_admitted, child_edges_admitted,
            plan_cap_pushdown_admitted,
        };
        use purrdf_sparql_algebra::{Query, SparqlParser};
        let query = SparqlParser::new()
            .parse_query("ASK { ?s <http://example.org/p> ?o FILTER(BOUND(?s)) }")
            .expect("caller-owned shallow fixture");
        let Query::Ask { pattern, .. } = &query else {
            unreachable!("ASK fixture");
        };
        let base = QueryWorkspace::<Refusal>::control_bytes().expect("actual account control");
        let (workspace, ledger, _) = account(base);
        let capability = workspace.capability();
        let edges = child_edges_admitted(pattern, &capability)
            .expect("one classified child stays in the original inline edge slots");
        assert_eq!(ledger.live.load(Ordering::Relaxed), base);
        let mut table = NodeAnalysisTable::default();
        let failure = analyze_pattern_admitted(pattern, &mut table, &capability)
            .expect_err("first native analysis backing storage is refused before growth");
        assert!(matches!(failure, EvalError::WorkspaceStopped));
        assert!(table.is_empty());
        assert_eq!(
            workspace
                .take_failure()
                .expect("original source refusal")
                .identity,
            7
        );
        assert_eq!(ledger.live.load(Ordering::Relaxed), base);
        drop(edges);
        drop(capability);
        drop(workspace);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);

        let (workspace, ledger, _) = account(base);
        let capability = workspace.capability();
        let failure = plan_cap_pushdown_admitted(pattern, Some(3), &capability)
            .expect_err("the original cap worklist is refused before its first allocation");
        assert!(matches!(failure, EvalError::WorkspaceStopped));
        assert_eq!(
            workspace
                .take_failure()
                .expect("same first refusal")
                .identity,
            7
        );
        assert_eq!(ledger.live.load(Ordering::Relaxed), base);
        drop(capability);
        drop(workspace);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn native_correlated_rows_and_maps_keep_original_grants_until_last_owner() {
        use purrdf_sparql_algebra::{
            Child, Expression, GraphPattern, GroundTerm, NamedNode, Variable,
        };
        let pattern = GraphPattern::Filter {
            expr: Expression::Exists(Child::new(GraphPattern::Bgp {
                patterns: Vec::new(),
            })),
            inner: Child::new(GraphPattern::Bgp {
                patterns: Vec::new(),
            }),
        };
        let (workspace, ledger, base) = account(1_000_000);
        let capability = workspace.capability();
        let copied = crate::expr::CorrelatedPattern::copy(&pattern, &capability)
            .expect("native original copy");
        let row = crate::expr::SubstitutionRow::build(&capability, |expr, term, memory| {
            let variable = Variable::from_admitted(capability.authored_text("outer")?);
            let iri = NamedNode::from_admitted(
                capability.authored_text("http://example.org/native-original")?,
            );
            memory
                .push(expr, (variable.clone(), Expression::NamedNode(iri.clone())))
                .map_err(|error| crate::expr::correlated_storage_error(memory, error))?;
            memory
                .push(term, (variable, GroundTerm::NamedNode(iri)))
                .map_err(|error| crate::expr::correlated_storage_error(memory, error))
        })
        .expect("native immutable row");
        let after_row = ledger.live.load(Ordering::Relaxed);
        let retained = row.clone();
        assert_eq!(
            ledger.live.load(Ordering::Relaxed),
            after_row,
            "ordinary row clone retains the original payload and child grant"
        );
        let wrapped = copied
            .first()
            .expect("move beneath original first-witness wrapper");
        let mut map = crate::expr::SubstitutionSourceMap::default();
        crate::enf::map_clone_admitted(
            &pattern,
            match wrapped.as_ref() {
                GraphPattern::Slice { inner, .. } => inner,
                _ => panic!("wrapper"),
            },
            &mut map,
            &capability,
        )
        .expect("actual native source mapping");
        let original_address = std::ptr::from_ref(&pattern) as usize;
        assert!(
            map.iter()
                .any(|(_, entry)| entry.source == original_address)
        );
        let map =
            super::SharedWorkspace::new_admitted(map, &capability).expect("original map control");
        let mut stack = crate::expr::CorrelatedMaps::default();
        stack.push(map, &capability).expect("original window");
        let fork = stack.clone();
        drop(stack);
        assert_eq!(fork.iter().count(), 1);
        assert_ne!(retained.term.as_slice(), []);
        drop(wrapped);
        drop(row);
        assert!(ledger.live.load(Ordering::Relaxed) > base);
        drop(capability);
        drop(workspace);
        assert!(ledger.live.load(Ordering::Relaxed) > 0);
        drop(retained);
        drop(fork);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn native_correlated_preparation_refusal_moves_first_cause_and_releases_partial_tree() {
        use purrdf_sparql_algebra::{Child, Expression, GraphPattern, Literal, Variable};
        let mut pattern = GraphPattern::Bgp {
            patterns: Vec::new(),
        };
        for index in 0..64 {
            pattern = GraphPattern::Extend {
                inner: Child::new(pattern),
                variable: Variable::new(format!("column{index}")),
                expression: Expression::Literal(Literal::new_simple("original lexical leaf")),
            };
        }
        let base = QueryWorkspace::<Refusal>::control_bytes().expect("account layout");
        for extra in [0, 1, 64, 256, 1024] {
            let (workspace, ledger, _) = account(base + extra);
            let capability = workspace.capability();
            let error = crate::eval::PreparedExists::build_admitted(&pattern, &capability)
                .err()
                .expect("the actual native AST cannot fit this original account");
            assert!(matches!(error, EvalError::WorkspaceStopped));
            drop(error);
            assert_eq!(
                ledger.live.load(Ordering::Relaxed),
                base,
                "partial native trees, source tables and analysis owners die on failure"
            );
            let cause = workspace
                .take_failure()
                .expect("original typed source refusal");
            assert_eq!(cause.identity, 7);
            assert_eq!(ledger.clones.load(Ordering::Relaxed), 0);
            assert!(
                workspace.take_failure().is_none(),
                "no copied or replaced provider cause"
            );
            drop(capability);
            drop(workspace);
            assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
        }
    }

    #[test]
    fn native_service_index_clones_keep_original_metadata_until_the_last_owner() {
        use purrdf_sparql_algebra::{Child, GraphPattern, NamedNodePattern, Variable};
        let pattern = GraphPattern::Service {
            name: NamedNodePattern::Variable(Variable::new("endpoint")),
            inner: Child::new(GraphPattern::Bgp {
                patterns: Vec::new(),
            }),
            silent: false,
        };
        let (workspace, ledger, base) = account(262_144);
        let capability = workspace.capability();
        let tree =
            crate::plan::Tree::build_admitted(&pattern, &capability).expect("native service shape");
        let index = tree.shape().endpoints().clone();
        assert!(!index.is_absent());
        drop(tree);
        let live = ledger.live.load(Ordering::Relaxed);
        assert!(live > base);
        let copy = index.clone();
        drop(index);
        assert_eq!(ledger.live.load(Ordering::Relaxed), live);
        drop(capability);
        drop(workspace);
        assert!(ledger.live.load(Ordering::Relaxed) > 0);
        drop(copy);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn native_service_metadata_refusal_keeps_first_cause_and_destroys_partial_owners() {
        use purrdf_sparql_algebra::{Child, GraphPattern, NamedNodePattern, Variable};
        let mut pattern = GraphPattern::Bgp {
            patterns: Vec::new(),
        };
        for ordinal in 0..64 {
            pattern = GraphPattern::Join {
                left: Child::new(pattern),
                right: Child::new(GraphPattern::Service {
                    name: NamedNodePattern::Variable(Variable::new(format!("endpoint{ordinal}"))),
                    inner: Child::new(GraphPattern::Bgp {
                        patterns: Vec::new(),
                    }),
                    silent: true,
                }),
            };
        }
        let base = QueryWorkspace::<Refusal>::control_bytes().expect("original account layout");
        for extra in [0, 1, 64, 256, 1024] {
            let (workspace, ledger, _) = account(base + extra);
            let capability = workspace.capability();
            let error = crate::plan::Tree::build_admitted(&pattern, &capability)
                .err()
                .expect("actual SERVICE preparation cannot fit");
            assert!(matches!(error, EvalError::WorkspaceStopped));
            drop(error);
            assert_eq!(ledger.live.load(Ordering::Relaxed), base);
            assert_eq!(
                workspace.take_failure().expect("original cause").identity,
                7
            );
            assert_eq!(ledger.clones.load(Ordering::Relaxed), 0);
            assert!(workspace.take_failure().is_none());
            drop(capability);
            drop(workspace);
            assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
        }
    }

    #[test]
    fn native_service_unsupported_retains_original_code_text_and_grant() {
        use purrdf_sparql_algebra::{Child, GraphPattern, NamedNodePattern, Variable};
        let dataset = purrdf_core::RdfDatasetBuilder::new()
            .freeze()
            .expect("empty source");
        let variable = Variable::new("endpoint");
        let node = GraphPattern::Service {
            name: NamedNodePattern::Variable(variable.clone()),
            inner: Child::new(GraphPattern::Bgp {
                patterns: Vec::new(),
            }),
            silent: true,
        };
        let mut resident = crate::EvalCtx::new(dataset.as_ref());
        let expected =
            crate::service_endpoints::eval_variable_endpoint(&node, &variable, true, &mut resident)
                .expect_err("no endpoint has no failed invocation to silence");
        let (workspace, ledger, base) = account(65_536);
        let capability = workspace.capability();
        let mut native = crate::EvalCtx::new(dataset.as_ref());
        native.growth = capability.clone();
        let error =
            crate::service_endpoints::eval_variable_endpoint(&node, &variable, true, &mut native)
                .expect_err("native unbound endpoint refusal");
        assert_eq!(error.to_string(), expected.to_string());
        assert_eq!(error.code(), expected.code());
        assert_eq!(error.code(), Some(EvalError::UNSUPPORTED_CODE));
        assert_eq!(error.diagnostic_code(), expected.diagnostic_code());
        assert!(matches!(&error, EvalError::NativeDiagnostic(value)
            if value.kind() == crate::NativeDiagnosticKind::UnclassifiedUnsupported));
        let live = ledger.live.load(Ordering::Relaxed);
        assert!(live > base);
        let copy = error.clone();
        drop(error);
        assert_eq!(ledger.live.load(Ordering::Relaxed), live);
        drop(native);
        drop(capability);
        drop(workspace);
        assert!(ledger.live.load(Ordering::Relaxed) > 0);
        drop(copy);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn native_service_literal_render_refusal_is_physical_and_silent_cannot_absorb_it() {
        let variable = purrdf_sparql_algebra::Variable::new("endpoint");
        let value = purrdf_core::TermValue::simple_literal("original endpoint".repeat(8192));
        let base = QueryWorkspace::<Refusal>::control_bytes().expect("original account layout");
        let (workspace, ledger, _) = account(base + 1);
        let capability = workspace.capability();
        let error = crate::service_endpoints::non_iri_endpoint(&variable, &value, &capability);
        assert!(matches!(&error, EvalError::WorkspaceStopped));
        let result = crate::remote::failed_invocation::<TermId>(
            "original caller endpoint",
            purrdf_core::SilencedKind::NotAnIri,
            error,
            true,
            &capability,
        );
        assert!(matches!(result, Err(EvalError::WorkspaceStopped)));
        drop(result);
        assert_eq!(ledger.live.load(Ordering::Relaxed), base);
        assert_eq!(
            workspace
                .take_failure()
                .expect("original typed refusal")
                .identity,
            7
        );
        assert_eq!(ledger.clones.load(Ordering::Relaxed), 0);
        drop(capability);
        drop(workspace);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
    }

    /// Recording the nodes that bind a path holds the scan of an expression around the path
    /// in the query's workspace: a wide filter is refused, with the workspace's own cause,
    /// where the same filter over few operands is admitted.
    #[test]
    fn the_scan_for_a_stateful_filter_around_a_bound_path_is_held_by_the_workspace() {
        let mut builder = purrdf_core::RdfDatasetBuilder::new();
        let [s, p] = ["s", "p"].map(|name| {
            builder
                .intern_iri(&format!("http://example.org/{name}"))
                .unwrap()
        });
        builder.push_quad(s, p, s, None).unwrap();
        let dataset = builder.freeze().unwrap();
        let pattern = |operands: usize| {
            let text = format!(
                "SELECT * WHERE {{ VALUES ?s {{ <http://example.org/s> }} \
                 {{ ?s <http://example.org/p>+ ?x FILTER(COALESCE({})) }} }}",
                vec!["?x"; operands].join(", ")
            );
            purrdf_sparql_algebra::SparqlParser::new()
                .parse_query(&text)
                .unwrap()
        };
        let enter = |operands: usize| {
            use purrdf_sparql_algebra::{GraphPattern, Query};
            let query = pattern(operands);
            let Query::Select { pattern, .. } = &query else {
                unreachable!("a SELECT was parsed")
            };
            let mut pending = vec![pattern];
            let (left, right) = loop {
                match pending
                    .pop()
                    .expect("the query joins its table and the group")
                {
                    GraphPattern::Join { left, right } => break (left, right),
                    GraphPattern::Project { inner, .. }
                    | GraphPattern::ProjectStar { inner, .. } => {
                        pending.push(inner);
                    }
                    other => panic!("{other:?}"),
                }
            };
            let mut ctx = crate::EvalCtx::new(dataset.as_ref());
            let rows = crate::eval(left, &mut ctx).unwrap();
            let base = QueryWorkspace::<Refusal>::control_bytes().unwrap();
            let (workspace, _, _) = account(base + 16_384);
            ctx.growth = workspace.capability();
            let entered = crate::path::enter_bound_paths(&rows, right, false, &mut ctx);
            (
                entered,
                workspace.take_failure().map(|cause| cause.identity),
            )
        };
        let (narrow, cause) = enter(2);
        assert!(narrow.is_ok() && cause.is_none(), "{narrow:?}");
        let (wide, cause) = enter(4_096);
        assert!(matches!(wide, Err(EvalError::WorkspaceStopped)), "{wide:?}");
        assert_eq!(cause, Some(7));
    }

    #[test]
    fn native_scope_preflight_failure_leaves_flags_maps_and_placeholders_unmodified() {
        let dataset = purrdf_core::RdfDatasetBuilder::new()
            .freeze()
            .expect("empty source");
        let base = QueryWorkspace::<Refusal>::control_bytes().expect("account layout");
        let (workspace, ledger, _) = account(base + 1);
        let capability = workspace.capability();
        let mut ctx = crate::EvalCtx::new(dataset.as_ref());
        ctx.growth = capability.clone();
        let refused =
            ctx.enter_substituted_exists(Some(crate::expr::SubstitutionSourceMap::default()), None);
        assert!(matches!(refused, Err(EvalError::WorkspaceStopped)));
        drop(refused);
        assert!(!ctx.in_substituted_exists);
        assert!(ctx.correlated_node_maps.last().is_none());
        assert!(ctx.deferred_exists.is_none());
        assert_eq!(ledger.live.load(Ordering::Relaxed), base);
        assert_eq!(
            workspace.take_failure().expect("original cause").identity,
            7
        );
        drop(ctx);
        drop(capability);
        drop(workspace);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn template_ordinal_and_native_term_keep_original_account_until_last_payload() {
        use purrdf_sparql_algebra::{
            Child, NamedNode, NamedNodePattern, TermPattern, TriplePattern,
        };
        let mut term = TermPattern::BlankNode(purrdf_sparql_algebra::BlankNode::new("deep"));
        for _ in 0..256 {
            term = TermPattern::Triple(Child::new(TriplePattern {
                subject: TermPattern::NamedNode(NamedNode::new_unchecked("http://example.org/s")),
                predicate: NamedNodePattern::NamedNode(NamedNode::new_unchecked(
                    "http://example.org/p",
                )),
                object: term,
            }));
        }
        let (workspace, ledger, base) = account(u64::MAX);
        let cap = workspace.capability();
        let ordinal =
            crate::template::resolve_term_admitted(&term, &crate::VarSchema::default(), &cap)
                .expect("native nested ordinals");
        let mut blanks = crate::template::TemplateBlanks::default();
        let mut counter = 0;
        let value = crate::template::instantiate_ground_term_admitted(
            &term,
            &mut blanks,
            &mut counter,
            Some("fresh_"),
            &cap,
        )
        .expect("native nested term")
        .expect("ground template");
        let mut leaf = &*value;
        let mut depth = 0;
        while let purrdf_core::TermValue::Triple { o, .. } = leaf {
            depth += 1;
            leaf = o;
        }
        assert_eq!(depth, 256);
        assert!(matches!(leaf, purrdf_core::TermValue::Blank { label, .. } if label == "fresh_c1"));
        assert_eq!(counter, 1);
        drop(blanks);
        let retained = ledger.live.load(Ordering::Relaxed);
        assert!(retained > base);
        drop(cap);
        drop(workspace);
        assert_eq!(ledger.live.load(Ordering::Relaxed), retained);
        drop(value);
        assert!(
            ledger.live.load(Ordering::Relaxed) > 0,
            "the ordinal still owns its boxes"
        );
        drop(ordinal);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn native_blank_reservations_share_fork_snapshot_and_keep_scope_collision_law() {
        let (workspace, ledger, _) = account(u64::MAX);
        let cap = workspace.capability();
        let mut parent = crate::ScratchInterner::default();
        parent
            .reserve_blank_identity_admitted("c1", purrdf_core::BlankScope::DEFAULT, &cap)
            .expect("default blank reservation");
        parent
            .reserve_blank_identity_admitted("other", purrdf_core::BlankScope(17), &cap)
            .expect("foreign scopes are unchanged");
        assert!(
            !parent
                .blank_label_is_reserved_admitted("other", &cap)
                .expect("native membership")
        );
        let before = ledger.live.load(Ordering::Relaxed);
        let mut fork = parent
            .fresh_for_user_function_admitted(&cap)
            .expect("shared blank snapshot");
        assert_eq!(
            ledger.live.load(Ordering::Relaxed),
            before,
            "snapshot clone allocates no table or label"
        );
        fork.reserve_blank_identity_admitted("c2", purrdf_core::BlankScope::DEFAULT, &cap)
            .expect("native copy on mutation");
        assert!(
            fork.blank_label_is_reserved_admitted("c1", &cap)
                .expect("old identity")
        );
        assert!(
            fork.blank_label_is_reserved_admitted("c2", &cap)
                .expect("new identity")
        );
        assert!(
            !parent
                .blank_label_is_reserved_admitted("c2", &cap)
                .expect("independent parent")
        );
        drop(parent);
        assert!(
            fork.blank_label_is_reserved_admitted("c1", &cap)
                .expect("shared original spelling")
        );
        drop(cap);
        drop(workspace);
        assert!(ledger.live.load(Ordering::Relaxed) > 0);
        drop(fork);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn native_template_initial_refusal_retains_original_typed_cause_without_minting() {
        use purrdf_sparql_algebra::{BlankNode, TermPattern};
        let term = TermPattern::BlankNode(BlankNode::new("never_minted"));
        let base = QueryWorkspace::<Refusal>::control_bytes().expect("account layout");
        let (workspace, ledger, _) = account(base);
        let cap = workspace.capability();
        let mut blanks = crate::template::TemplateBlanks::default();
        let mut counter = 0;
        let failure = crate::template::instantiate_ground_term_admitted(
            &term,
            &mut blanks,
            &mut counter,
            None,
            &cap,
        )
        .expect_err("first actual work array must be admitted before construction");
        assert!(matches!(failure, EvalError::WorkspaceStopped));
        assert!(blanks.is_empty());
        assert_eq!(counter, 0);
        assert_eq!(
            workspace
                .take_failure()
                .expect("original typed refusal")
                .identity,
            7
        );
        drop(blanks);
        drop(cap);
        drop(workspace);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn constructed_cells_keep_original_payloads_after_context_and_account() {
        let input = native_grounding_input(12);
        let (workspace, ledger, _) = account(1_000_000);
        let capability = workspace.capability();
        let mut cells = super::ConstructedCells::default();
        let mut child = super::ConstructedCells::default();
        cells
            .push_admitted(
                (
                    capability
                        .blank("cell-a", purrdf_core::BlankScope::DEFAULT)
                        .unwrap(),
                    capability.iri(purrdf_iri::vocab::rdf::FIRST).unwrap(),
                    capability.clone_term(&input).unwrap(),
                ),
                &capability,
            )
            .unwrap();
        child
            .push_admitted(
                (
                    capability
                        .blank("cell-b", purrdf_core::BlankScope::DEFAULT)
                        .unwrap(),
                    capability.iri(purrdf_iri::vocab::rdf::REST).unwrap(),
                    capability.iri(purrdf_iri::vocab::rdf::NIL).unwrap(),
                ),
                &capability,
            )
            .unwrap();
        cells.append_admitted(&mut child, &capability).unwrap();
        assert!(child.is_empty());
        assert_eq!(cells.len(), 2);
        assert!(matches!(cells[0].2, purrdf_core::TermValue::Triple { .. }));
        drop(child);
        drop(capability);
        drop(workspace);
        assert!(
            ledger.live.load(Ordering::Relaxed) > 0,
            "the retained cell payload and both metadata arrays own their original grant"
        );
        cells.truncate(1);
        assert_eq!(cells.len(), 1);
        assert!(ledger.live.load(Ordering::Relaxed) > 0);
        drop(cells);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
        assert_eq!(ledger.clones.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn constructed_metadata_refusal_publishes_no_cell_and_preserves_original_cause() {
        let base = QueryWorkspace::<Refusal>::control_bytes().unwrap();
        // Admit the three real lexical payloads and their concrete grant boxes,
        // then refuse the first actual constructed-cell metadata array.
        let inputs = ["urn:s", "urn:p", "urn:o"];
        let control = u64::try_from(size_of::<super::WorkspaceCharge<Refusal>>()).unwrap();
        let input_bytes = inputs
            .iter()
            .try_fold(0u64, |bytes, text| {
                bytes
                    .checked_add(u64::try_from(text.len()).unwrap())
                    .and_then(|bytes| bytes.checked_add(control))
            })
            .unwrap();
        let limit = base.checked_add(input_bytes).unwrap();
        let (workspace, ledger, _) = account(limit);
        let capability = workspace.capability();
        let terms = (
            capability.iri(inputs[0]).unwrap(),
            capability.iri(inputs[1]).unwrap(),
            capability.iri(inputs[2]).unwrap(),
        );
        assert_eq!(ledger.live.load(Ordering::Relaxed), limit);
        assert!(workspace.take_failure().is_none());
        let mut cells = super::ConstructedCells::default();
        let refusal = cells.push_admitted(terms, &capability).unwrap_err();
        assert!(matches!(refusal, EvalError::WorkspaceStopped));
        assert!(cells.is_empty());
        assert_eq!(
            ledger.live.load(Ordering::Relaxed),
            base,
            "refusal precedes metadata allocation and all input payloads are destroyed"
        );
        assert_eq!(workspace.take_failure().unwrap().identity, 7);
        assert_eq!(ledger.clones.load(Ordering::Relaxed), 0);
        drop(cells);
        drop(capability);
        drop(workspace);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn native_term_debug_matches_original_bytes_and_retains_diagnostic_on_clone() {
        let input = native_grounding_input(48);
        let expected = format!("{input:?}");
        let (workspace, ledger, base) = account(1_000_000);
        let capability = workspace.capability();
        let debug = super::WorkspaceDebug::new(&input, &capability);
        let diagnostic = crate::error::NativeDiagnostic::render(
            crate::error::NativeDiagnosticKind::Data,
            format_args!("{debug:?}"),
            &capability,
        )
        .unwrap();
        assert!(debug.take_failure().is_none());
        assert_eq!(diagnostic.message(), expected);
        let retained = ledger.live.load(Ordering::Relaxed);
        assert!(retained > base);
        let clone = diagnostic.clone();
        assert_eq!(ledger.live.load(Ordering::Relaxed), retained);
        drop(debug);
        drop(diagnostic);
        drop(capability);
        drop(workspace);
        assert!(ledger.live.load(Ordering::Relaxed) > 0);
        assert_eq!(clone.message(), expected);
        drop(clone);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn native_term_debug_refuses_actual_worklist_growth_before_diagnostic_copy() {
        let input = native_grounding_input(48);
        let base = QueryWorkspace::<Refusal>::control_bytes().unwrap();
        let (workspace, ledger, _) = account(base + 1);
        let capability = workspace.capability();
        let debug = super::WorkspaceDebug::new(&input, &capability);
        let diagnostic = crate::error::NativeDiagnostic::error(
            crate::error::NativeDiagnosticKind::Data,
            format_args!("{debug:?}"),
            &capability,
        );
        let refusal = debug
            .take_failure()
            .expect("original native worklist refusal");
        assert!(matches!(refusal, EvalError::WorkspaceStopped));
        assert!(matches!(diagnostic, EvalError::WorkspaceStopped));
        assert_eq!(workspace.take_failure().unwrap().identity, 7);
        assert_eq!(ledger.live.load(Ordering::Relaxed), base);
        assert_eq!(ledger.clones.load(Ordering::Relaxed), 0);
        drop(debug);
        drop(capability);
        drop(workspace);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn service_metadata_retains_original_grant_through_shallow_attestation_clone() {
        use crate::property_fn::{PfCursor, PfRow, ServiceLevel};
        struct LateReason;
        impl PfCursor for LateReason {
            fn next(&mut self) -> Result<Option<PfRow>, EvalError> {
                Ok(None)
            }
            fn service_level_with_workspace(
                &self,
                workspace: &crate::WorkspaceCapability,
            ) -> Result<ServiceLevel, EvalError> {
                ServiceLevel::incomplete_admitted("shard three is rebuilding", workspace)
            }
        }
        let (workspace, ledger, base) = account(65_536);
        let capability = workspace.capability();
        let service = crate::property_fn::service_level_contained_admitted(
            &LateReason,
            "http://example.org/pf",
            &capability,
        )
        .unwrap();
        let clone = service.clone();
        let original = ledger.live.load(Ordering::Relaxed);
        drop(service);
        assert_eq!(ledger.live.load(Ordering::Relaxed), original);
        let ServiceLevel::Incomplete { reason } = &clone else {
            panic!("incomplete attestation");
        };
        assert_eq!(reason.as_str(), "shard three is rebuilding");
        drop(clone);
        assert_eq!(ledger.live.load(Ordering::Relaxed), base);
    }

    #[test]
    fn service_response_retains_original_buffers_and_refuses_detached_extraction() {
        use crate::remote::{AdmittedResolvedBindings, ResolvedBindings};
        let (workspace, ledger, base) = account(65_536);
        let capability = workspace.capability();
        let response = AdmittedResolvedBindings::try_build(&capability, |memory| {
            let mut rows = Vec::new();
            for _ in 0..3 {
                memory.push(&mut rows, Vec::new())?;
            }
            Ok(ResolvedBindings {
                variables: Vec::new(),
                rows,
                cell_limit_exceeded_at: None,
            })
        })
        .expect("native response");
        let live = ledger.live.load(Ordering::Relaxed);
        assert!(live > base);
        let response = response
            .try_into_resident()
            .expect_err("bounded response cannot shed original grants");
        drop(workspace);
        assert_eq!(ledger.live.load(Ordering::Relaxed), live);
        assert_eq!(response.bindings().rows.len(), 3);
        drop(response);
        assert_eq!(ledger.live.load(Ordering::Relaxed), base);
        drop(capability);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn service_error_clone_keeps_original_text_and_control_without_allocation() {
        use crate::remote::AdmittedRemoteError;
        let (workspace, ledger, base) = account(65_536);
        let capability = workspace.capability();
        let error = AdmittedRemoteError::message(
            purrdf_core::SilencedKind::Decode,
            "malformed endpoint result",
            &capability,
        )
        .unwrap();
        let live = ledger.live.load(Ordering::Relaxed);
        let copy = error.clone();
        drop(error);
        drop(workspace);
        assert_eq!(ledger.live.load(Ordering::Relaxed), live);
        assert_eq!(
            copy.error(),
            &crate::remote::RemoteError::Decode("malformed endpoint result".to_owned())
        );
        drop(copy);
        assert_eq!(ledger.live.load(Ordering::Relaxed), base);
    }

    #[test]
    fn bounded_service_and_http_refuse_unpriced_opaque_hosts_before_dispatch() {
        use crate::remote::{
            RemoteError, ResolvedBindings, ServiceRequest, ServiceResolutionError, ServiceResolver,
        };
        use crate::remote_http::exchange_admitted;
        use crate::{HttpExchange, HttpExchangeRequest, HttpFailure, HttpMethod, HttpOutcome};
        struct Opaque(AtomicUsize);
        impl ServiceResolver for Opaque {
            fn resolve(&self, _: ServiceRequest<'_>) -> Result<ResolvedBindings, RemoteError> {
                self.0.fetch_add(1, Ordering::Relaxed);
                Ok(ResolvedBindings {
                    variables: Vec::new(),
                    rows: Vec::new(),
                    cell_limit_exceeded_at: None,
                })
            }
        }
        impl HttpExchange for Opaque {
            fn exchange(&self, _: HttpExchangeRequest<'_>) -> Result<HttpOutcome, HttpFailure> {
                self.0.fetch_add(1, Ordering::Relaxed);
                Err(HttpFailure::Fault(
                    "an unpriced exchange must not run".to_owned(),
                ))
            }
        }
        let (workspace, ledger, base) = account(65_536);
        let capability = workspace.capability();
        let source = Opaque(AtomicUsize::new(0));
        assert!(matches!(
            source.resolve_admitted(
                ServiceRequest::new("http://example.org/service", "SELECT * {}"),
                capability.clone()
            ),
            Err(ServiceResolutionError::Operational(
                EvalError::WorkspaceUnpriced("opaque SERVICE resolver")
            ))
        ));
        assert!(matches!(
            exchange_admitted(
                &source,
                HttpExchangeRequest {
                    method: HttpMethod::Post,
                    target: "http://example.org/service",
                    fixed_headers: &[("user-agent", "fixture")],
                    profile_headers: &[],
                    body: b"SELECT * {}",
                    timeout: std::time::Duration::from_secs(1),
                    stop: None
                },
                &capability
            ),
            Err(ServiceResolutionError::Operational(
                EvalError::WorkspaceUnpriced("opaque HTTP exchange")
            ))
        ));
        assert_eq!(source.0.load(Ordering::Relaxed), 0);
        assert_eq!(ledger.live.load(Ordering::Relaxed), base);
    }

    #[test]
    fn native_in_process_service_and_http_decode_preserve_bags_under_original_grants() {
        use crate::remote::{ServiceRequest, ServiceResolver};
        use crate::remote_http::HttpRemoteQuerySource;
        use crate::{HttpBodyError, HttpExchange, HttpExchangeRequest, HttpFailure, HttpOutcome};
        use std::sync::atomic::AtomicBool;
        struct Native {
            decoder_ready: Option<Arc<AtomicBool>>,
        }
        impl HttpExchange for Native {
            fn exchange(&self, _: HttpExchangeRequest<'_>) -> Result<HttpOutcome, HttpFailure> {
                panic!("bounded production must use the native exchange body")
            }
            fn exchange_with_memory(
                &self,
                _: HttpExchangeRequest<'_>,
                memory: &mut purrdf_lex::allocation::Memory<
                    '_,
                    dyn purrdf_lex::allocation::Admission,
                >,
            ) -> Option<Result<Vec<u8>, HttpBodyError>> {
                let body = memory
                    .collect(br#"{"head":{"vars":["x"]},"results":{"bindings":[{"x":{"type":"literal","value":"same"}},{"x":{"type":"literal","value":"same"}}]}}"#.iter().copied())
                    .map_err(Into::into);
                if body.is_ok()
                    && let Some(ready) = &self.decoder_ready
                {
                    ready.store(true, Ordering::Relaxed);
                }
                Some(body)
            }
        }
        let (workspace, ledger, base) = account(4_194_304);
        let capability = workspace.capability();
        let dataset = purrdf_core::RdfDatasetBuilder::new().freeze().unwrap();
        let source = crate::service::InProcessServiceResolver::new()
            .with_endpoint("http://example.org/service", dataset);
        let local = source
            .resolve_admitted(
                ServiceRequest::new(
                    "http://example.org/service",
                    "SELECT ?x WHERE {VALUES ?x {1 1}}",
                ),
                capability.clone(),
            )
            .expect("same native evaluator");
        assert_eq!(local.bindings().variables[0].as_str(), "x");
        assert_eq!(local.bindings().rows.len(), 2);
        assert!(ledger.live.load(Ordering::Relaxed) > base);
        drop(local);
        assert_eq!(ledger.live.load(Ordering::Relaxed), base);
        let http = HttpRemoteQuerySource::new(Native {
            decoder_ready: None,
        })
        .resolve_admitted(
            ServiceRequest::new("http://example.org/service", "SELECT ?x {}"),
            capability,
        )
        .expect("native transport and decoder");
        assert_eq!(http.bindings().rows.len(), 2);
        assert_eq!(http.bindings().rows[0], http.bindings().rows[1]);
        drop(http);
        assert_eq!(ledger.live.load(Ordering::Relaxed), base);

        // Refuse the decoder's vector growth after an original header string
        // exists. This is an owned JSON refusal, beyond initial plain Storage.
        struct LateReservation {
            ledger: Arc<Ledger>,
            ready: Arc<AtomicBool>,
            decoder_growths: Arc<AtomicUsize>,
        }
        impl WorkspaceReservation for LateReservation {
            type Error = Refusal;
            fn resize(&mut self, bytes: u64) -> Result<(), Refusal> {
                let old = self.ledger.live.load(Ordering::Relaxed);
                if self.ready.load(Ordering::Relaxed)
                    && bytes > old
                    && self.decoder_growths.fetch_add(1, Ordering::Relaxed) == 2
                {
                    return Err(Refusal {
                        identity: 7,
                        clones: Arc::clone(&self.ledger.clones),
                    });
                }
                self.ledger.live.store(bytes, Ordering::Relaxed);
                Ok(())
            }
        }
        impl Drop for LateReservation {
            fn drop(&mut self) {
                self.ledger.live.store(0, Ordering::Relaxed);
            }
        }
        let ready = Arc::new(AtomicBool::new(false));
        let growths = Arc::new(AtomicUsize::new(0));
        let failed_ledger = Arc::new(Ledger {
            live: AtomicU64::new(base),
            clones: Arc::new(AtomicUsize::new(0)),
            limit: 4_194_304,
        });
        let failed: QueryWorkspace<Refusal> = QueryWorkspace::owned(
            Box::new(LateReservation {
                ledger: Arc::clone(&failed_ledger),
                ready: Arc::clone(&ready),
                decoder_growths: Arc::clone(&growths),
            }),
            0,
        )
        .unwrap();
        let error = HttpRemoteQuerySource::new(Native {
            decoder_ready: Some(ready),
        })
        .resolve_admitted(
            ServiceRequest::new("http://example.org/service", "SELECT ?x {}"),
            failed.capability(),
        )
        .expect_err("the original decoder growth refuses after retaining text");
        assert!(matches!(
            error,
            crate::remote::ServiceResolutionError::Operational(EvalError::WorkspaceStopped)
        ));
        assert_eq!(growths.load(Ordering::Relaxed), 3);
        assert_eq!(failed.take_failure().unwrap().identity, 7);
        assert_eq!(failed_ledger.clones.load(Ordering::Relaxed), 0);
        assert_eq!(failed_ledger.live.load(Ordering::Relaxed), base);
        let neighbor = HttpRemoteQuerySource::new(Native {
            decoder_ready: None,
        })
        .resolve_admitted(
            ServiceRequest::new("http://example.org/service", "SELECT ?x {}"),
            workspace.capability(),
        )
        .expect("a healthy original account still decodes its duplicate bag");
        assert_eq!(neighbor.bindings().rows.len(), 2);
        drop(neighbor);
        assert_eq!(ledger.live.load(Ordering::Relaxed), base);
        drop(failed);
        assert_eq!(failed_ledger.live.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn native_response_first_growth_refusal_releases_every_working_buffer() {
        use crate::remote::{AdmittedResolvedBindings, ResolvedBindings, ServiceResolutionError};
        let base = QueryWorkspace::<Refusal>::control_bytes().unwrap();
        let (workspace, ledger, _) = account(base);
        let capability = workspace.capability();
        let response = AdmittedResolvedBindings::try_build(&capability, |memory| {
            let mut rows = Vec::new();
            memory.push(&mut rows, Vec::new())?;
            Ok(ResolvedBindings {
                variables: Vec::new(),
                rows,
                cell_limit_exceeded_at: None,
            })
        });
        assert!(matches!(
            response,
            Err(ServiceResolutionError::Operational(
                EvalError::WorkspaceStopped
            ))
        ));
        assert_eq!(ledger.live.load(Ordering::Relaxed), base);
        drop(capability);
        drop(workspace);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn resident_view_native_copy_needs_no_dictionary_certificate_and_keeps_original_payload_grant()
    {
        let mut builder = purrdf_core::RdfDatasetBuilder::new();
        let subject = builder.intern_iri("http://example.org/s").unwrap();
        let predicate = builder.intern_iri("http://example.org/p").unwrap();
        let literal = builder
            .intern_literal(purrdf_core::RdfLiteral::simple("original lexical value"))
            .unwrap();
        let nested = builder.intern_triple(subject, predicate, literal).unwrap();
        let root = builder.intern_triple(subject, predicate, nested).unwrap();
        builder.push_quad(subject, predicate, root, None).unwrap();
        let dataset = builder.freeze().expect("valid RDF 1.2 object nesting");
        assert!(purrdf_core::DatasetView::max_owned_term_bytes(dataset.as_ref()).is_none());
        let expected = purrdf_core::DatasetView::term_value(dataset.as_ref(), root).unwrap();
        let (workspace, ledger, base) = account(262_144);
        let capability = workspace.capability();
        let scratch = crate::scratch::ScratchInterner::default();
        let value = scratch
            .try_owned_value_of(
                dataset.as_ref(),
                crate::scratch::SolutionTerm::Existing(root),
                &capability,
                |error| match error {},
            )
            .expect("native source copy uses actual owners");
        assert_eq!(&*value, &expected);
        assert!(ledger.live.load(Ordering::Relaxed) > base);
        drop(capability);
        drop(workspace);
        assert!(ledger.live.load(Ordering::Relaxed) > 0);
        assert_eq!(&*value, &expected);
        drop(value);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn native_term_materialization_refusal_destroys_partial_strings_boxes_and_work_before_refund() {
        let mut builder = purrdf_core::RdfDatasetBuilder::new();
        let subject = builder.intern_iri("http://example.org/s").unwrap();
        let predicate = builder.intern_iri("http://example.org/p").unwrap();
        let literal = builder
            .intern_literal(purrdf_core::RdfLiteral::simple(
                "large original lexical value".repeat(8192),
            ))
            .unwrap();
        let nested = builder.intern_triple(subject, predicate, literal).unwrap();
        let root = builder.intern_triple(subject, predicate, nested).unwrap();
        builder.push_quad(subject, predicate, root, None).unwrap();
        let dataset = builder.freeze().expect("valid RDF 1.2 object nesting");
        let base = QueryWorkspace::<Refusal>::control_bytes().expect("original account layout");
        for extra in [0, 1, 64, 512, 1024] {
            let (workspace, ledger, _) = account(base + extra);
            let capability = workspace.capability();
            let scratch = crate::scratch::ScratchInterner::default();
            let error = scratch
                .try_value_of_admitted(
                    dataset.as_ref(),
                    crate::scratch::SolutionTerm::Existing(root),
                    &capability,
                    |error| match error {},
                )
                .expect_err("actual payload cannot fit this original account");
            assert!(matches!(error, EvalError::WorkspaceStopped));
            drop(error);
            assert_eq!(ledger.live.load(Ordering::Relaxed), base);
            assert_eq!(
                workspace
                    .take_failure()
                    .expect("exact first cause")
                    .identity,
                7
            );
            assert_eq!(ledger.clones.load(Ordering::Relaxed), 0);
            assert!(workspace.take_failure().is_none());
            drop(capability);
            drop(workspace);
            assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
        }
    }

    /// Inject an allocator refusal after an originally admitted partial cell.
    /// The ordinary lookup succeeds, so using the old unadmitted copy path
    /// would incorrectly publish a value instead of the native refusal.
    #[test]
    fn materialization_preserves_allocator_refusal_and_refunds_partial_cell() {
        struct AllocationFault;
        impl purrdf_core::DatasetView for AllocationFault {
            type Id = TermId;
            type ReadError = std::convert::Infallible;
            type TermGuard<'a> = purrdf_core::TermRef<'a>;
            type ProbePlan = ();
            fn quads(&self) -> impl Iterator<Item = purrdf_core::QuadIds> + '_ {
                std::iter::empty()
            }
            fn resolve(&self, _: TermId) -> Result<Self::TermGuard<'_>, Self::ReadError> {
                Ok(purrdf_core::TermRef::Iri("http://example.org/original"))
            }
            fn term_id_by_value(
                &self,
                _: &purrdf_core::TermValue,
            ) -> Result<Option<TermId>, Self::ReadError> {
                Ok(None)
            }
            fn capabilities(&self) -> purrdf_core::RdfStoreCapabilities {
                purrdf_core::RdfStoreCapabilities::default()
            }
            fn term_count(&self) -> u64 {
                1
            }
            fn max_owned_term_bytes(&self) -> Option<u64> {
                Some(1024)
            }
            fn probe_plan(&self, _: bool, _: bool, _: bool, _: purrdf_core::GraphMatch) {}
            fn quads_for_pattern_with_plan(
                &self,
                (): &(),
                _: Option<TermId>,
                _: Option<TermId>,
                _: Option<TermId>,
                _: purrdf_core::GraphMatch,
            ) -> impl Iterator<Item = purrdf_core::QuadIds> + '_ {
                std::iter::empty()
            }
            fn term_value_with_memory<S: purrdf_lex::allocation::Admission + ?Sized, E>(
                &self,
                _: TermId,
                memory: &mut purrdf_lex::allocation::Memory<'_, S>,
                _: impl Fn(purrdf_core::TermLookupError<Self::ReadError>) -> E,
                storage_error: impl Fn(
                    purrdf_lex::allocation::StorageError,
                    &mut purrdf_lex::allocation::Memory<'_, S>,
                ) -> E,
            ) -> Result<purrdf_core::TermValue, E> {
                let partial = memory
                    .string("http://example.org/original")
                    .map_err(|error| storage_error(error, memory))?;
                let error = storage_error(
                    purrdf_lex::allocation::StorageError::AllocationFailed,
                    memory,
                );
                memory
                    .release_string(partial)
                    .map_err(|error| storage_error(error, memory))?;
                Err(error)
            }
        }
        let mut builder = purrdf_core::RdfDatasetBuilder::new();
        let root = builder.intern_iri("http://example.org/original").unwrap();
        let (workspace, ledger, base) = account(65_536);
        let capability = workspace.capability();
        let error = crate::scratch::ScratchInterner::default()
            .try_value_of_admitted(
                &AllocationFault,
                crate::scratch::SolutionTerm::Existing(root),
                &capability,
                |error| match error {},
            )
            .expect_err("an allocation failure cannot publish a cell");
        assert!(matches!(error, EvalError::AllocationFailed { .. }));
        assert!(workspace.take_failure().is_none());
        assert_eq!(ledger.live.load(Ordering::Relaxed), base);
        drop(capability);
        drop(workspace);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn materialization_keeps_original_datatype_read_failure_without_a_view_maximum() {
        let mut builder = purrdf_core::RdfDatasetBuilder::new();
        let subject = builder.intern_iri("http://example.org/s").unwrap();
        let predicate = builder.intern_iri("http://example.org/p").unwrap();
        let datatype = builder
            .intern_iri(purrdf_xsd::datatype::XSD_STRING)
            .unwrap();
        let literal = builder
            .intern_literal(purrdf_core::RdfLiteral::simple("original lexical"))
            .unwrap();
        let root = builder.intern_triple(subject, predicate, literal).unwrap();
        builder.push_quad(subject, predicate, root, None).unwrap();
        let dataset = builder.freeze().expect("valid RDF 1.2 terms");
        let (workspace, ledger, base) = account(262_144);
        let capability = workspace.capability();
        let view = GroundFaultView {
            inner: dataset.as_ref(),
            failed_id: datatype,
            failure: || Refusal {
                identity: 41,
                clones: ledger.clones.clone(),
            },
        };
        assert!(purrdf_core::DatasetView::max_owned_term_bytes(&view).is_none());
        let scratch = crate::scratch::ScratchInterner::default();
        let error = scratch
            .try_value_of_admitted(
                &view,
                crate::scratch::SolutionTerm::Existing(root),
                &capability,
                |error| workspace.source_error(error),
            )
            .expect_err("exact datatype read fails after completed leaves");
        assert!(matches!(error, EvalError::WorkspaceStopped));
        drop(error);
        assert_eq!(ledger.live.load(Ordering::Relaxed), base);
        assert_eq!(
            workspace
                .take_failure()
                .expect("original source cause")
                .identity,
            41
        );
        assert_eq!(ledger.clones.load(Ordering::Relaxed), 0);
        drop(capability);
        drop(workspace);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn nested_native_service_denial_keeps_inner_type_and_original_error_owner() {
        use crate::remote::{
            AdmittedResolvedBindings, RemoteError, ResolvedBindings, ServiceBuildError,
            ServiceRequest, ServiceResolutionError, ServiceResolver,
        };
        const INNER: &str = "http://example.org/inner";
        const OUTER: &str = "http://example.org/outer";
        struct Forward<'a>(&'a purrdf_core::RdfDataset);
        impl ServiceResolver for Forward<'_> {
            fn resolve(
                &self,
                request: ServiceRequest<'_>,
            ) -> Result<ResolvedBindings, RemoteError> {
                crate::remote::resident_resolution(
                    self.resolve_admitted(request, crate::WorkspaceCapability::resident()),
                )
            }
            fn resolve_admitted(
                &self,
                request: ServiceRequest<'_>,
                workspace: crate::WorkspaceCapability,
            ) -> Result<AdmittedResolvedBindings, ServiceResolutionError> {
                if let Some(trip) = request.stop_trip() {
                    return Err(crate::remote::invocation_error(trip, &workspace)?);
                }
                if request.endpoint == INNER {
                    let mut frame = super::LexicalFrame::new(&workspace);
                    let error = {
                        let mut memory = purrdf_lex::allocation::Memory::new(&mut frame);
                        let endpoint = memory.string(request.endpoint).map_err(|error| {
                            memory
                                .admission_mut()
                                .storage_error(error, "denial endpoint")
                        })?;
                        let message = memory.string("tenant blocked").map_err(|error| {
                            memory
                                .admission_mut()
                                .storage_error(error, "denial message")
                        })?;
                        RemoteError::HostDenied { endpoint, message }
                    };
                    return Err(crate::remote::build_error(
                        ServiceBuildError::Remote(error),
                        frame,
                    ));
                }
                crate::remote::evaluate_in_memory_admitted(self.0, request, self, &workspace, None)
            }
        }
        let dataset = purrdf_core::RdfDatasetBuilder::new().freeze().unwrap();
        let resolver = Forward(dataset.as_ref());
        let query = "SELECT ?x WHERE { SERVICE <http://example.org/inner> { ?x ?p ?o } }";
        let resident = resolver
            .resolve(ServiceRequest::new(OUTER, query))
            .unwrap_err();
        assert!(matches!(
            resident,
            RemoteError::HostDenied { endpoint, message }
                if endpoint == INNER && message == "tenant blocked"
        ));

        let (workspace, ledger, base) = account(2_000_000);
        let capability = workspace.capability();
        let error = resolver
            .resolve_admitted(ServiceRequest::new(OUTER, query), capability.clone())
            .unwrap_err();
        let ServiceResolutionError::Invocation(error) = error else {
            panic!("native nested denial remains the original invocation class")
        };
        assert!(matches!(
            error.error(),
            RemoteError::HostDenied { endpoint, message }
                if endpoint == INNER && message == "tenant blocked"
        ));
        assert!(ledger.live.load(Ordering::Relaxed) > base);
        assert!(!workspace.has_failed());
        assert_eq!(ledger.clones.load(Ordering::Relaxed), 0);
        drop(capability);
        drop(workspace);
        assert!(ledger.live.load(Ordering::Relaxed) > 0);
        assert!(matches!(error.error(), RemoteError::HostDenied { .. }));
        drop(error);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
    }
}
