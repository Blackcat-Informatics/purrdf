// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Whole-tree walks that spend heap, never machine stack: the work list every
//! such walk keeps ([`WorkList`]), and the `Debug` writer ([`write_debug`]) that
//! prints a recursive type exactly as `#[derive(Debug)]` would, one token at a
//! time.
//!
//! A tree nested as deep as memory allows cannot be walked by recursion: the
//! glue `#[derive]` writes recurses once per level, and a stack overflow is an
//! abort no caller can catch. Every recursive type of the workspace — terms,
//! composite values, geometries, query algebra — therefore walks itself over a
//! work list, and prints itself through one writer. Both live here, below every
//! crate that owns such a type.
//!
//! # The `Debug` script
//!
//! A type describes one node of its value as a flat run of [`Tok`]s — struct and
//! variant names, field names, leaves — and names each nested value as a
//! [`Tok::Node`], which [`write_debug`] expands in place when it pops it. The bytes
//! are the derive's exactly: the separators, the brackets, a bare one-element
//! tuple's trailing comma, and the pretty form's four spaces of indentation per
//! open container are the rules of the standard library's `DebugStruct`,
//! `DebugTuple` and `DebugList` builders and of the `PadAdapter` they nest once
//! per level.
//! Scripts containing only standard primitive leaves can use
//! [`write_debug_scalars`] to preserve every formatter option as well.
//!
//! ```rust
//! use core::fmt;
//!
//! use purrdf_lex::walk::{Tok, WorkList, write_debug};
//!
//! enum Tree {
//!     Leaf(u8),
//!     Pair(Box<Tree>, Box<Tree>),
//! }
//!
//! impl fmt::Debug for Tree {
//!     fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
//!         write_debug(f, self, |node, out: &mut WorkList<Tok<&Tree, &u8>, 8>| match node {
//!             Tree::Leaf(value) => out.extend([Tok::Tuple("Leaf"), Tok::Leaf(value), Tok::EndTuple]),
//!             Tree::Pair(left, right) => out.extend([
//!                 Tok::Tuple("Pair"),
//!                 Tok::Node(&**left),
//!                 Tok::Node(&**right),
//!                 Tok::EndTuple,
//!             ]),
//!         })
//!     }
//! }
//!
//! let tree = Tree::Pair(Box::new(Tree::Leaf(1)), Box::new(Tree::Leaf(2)));
//! assert_eq!(format!("{tree:?}"), "Pair(Leaf(1), Leaf(2))");
//! assert_eq!(
//!     format!("{tree:#?}"),
//!     "Pair(\n    Leaf(\n        1,\n    ),\n    Leaf(\n        2,\n    ),\n)"
//! );
//! ```

use core::fmt::{self, Write as _};

mod scalar;
mod sort;

pub use scalar::{DebugScalar, write_debug_scalars};
pub use sort::{
    HeapSortFrame, partition_prefix, try_dedup_by, try_equal_range_by, try_heap_pop_by,
    try_heap_push_by, try_partition_unique_by, try_sort_unstable_by,
};

/// Append one element after reserving its destination.
///
/// # Errors
/// Returns the native reservation failure before changing the vector's length.
pub fn try_push<T>(values: &mut Vec<T>, value: T) -> Result<(), std::collections::TryReserveError> {
    values.try_reserve(1)?;
    values.push(value);
    Ok(())
}

/// A buffer owner that reserves storage before publishing vector elements.
///
/// The owner chooses the growth, admission and refund policy. These shared
/// construction methods introduce no separate allocator or ownership account.
pub trait VecReserve {
    /// The owner's original admission or physical allocation failure.
    type Error;

    /// Ensure room for `additional` elements before any element is copied.
    ///
    /// Success must leave capacity for the current length plus `additional`.
    ///
    /// # Errors
    ///
    /// Returns the owner's original failure before publishing new elements.
    fn reserve<T>(&mut self, values: &mut Vec<T>, additional: usize) -> Result<(), Self::Error>;

    /// Publish one element after its destination is reserved.
    ///
    /// # Errors
    ///
    /// Returns the reservation failure before changing the vector's length.
    fn push<T>(&mut self, values: &mut Vec<T>, value: T) -> Result<(), Self::Error> {
        self.reserve(values, 1)?;
        values.push(value);
        Ok(())
    }

    /// Copy borrowed elements into an originally reserved destination.
    ///
    /// # Errors
    ///
    /// Returns the owner's reservation failure before copying any element.
    fn copy<T: Copy>(&mut self, input: &[T]) -> Result<Vec<T>, Self::Error> {
        let mut values = Vec::new();
        self.reserve(&mut values, input.len())?;
        values.extend_from_slice(input);
        Ok(values)
    }
}

/// A stack holding its first `N` entries inline and the rest on the heap.
///
/// A walk over a shallow tree — the common case — never grows past `N` pending
/// entries, so it allocates nothing of its own: an iterative `Clone`, `==`,
/// `Hash`, `Debug` or drop costs the allocations of the tree it builds and no
/// others. A deep or wide tree spills, and is walked in heap memory rather than
/// on the machine stack.
pub struct WorkList<T, const N: usize> {
    inline: [Option<T>; N],
    /// How many of `inline`'s slots are occupied, from the bottom.
    held: usize,
    /// Entries past the first `N`; non-empty only when `inline` is full.
    spill: Vec<T>,
}

impl<T, const N: usize> fmt::Debug for WorkList<T, N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkList")
            .field("len", &self.len())
            .finish_non_exhaustive()
    }
}

purrdf_hash::default_from_new!([T, const N: usize] WorkList<T, N>);

impl<T, const N: usize> WorkList<T, N> {
    /// An empty stack; it allocates nothing until it holds more than `N` entries.
    #[must_use]
    pub fn new() -> Self {
        Self {
            inline: core::array::from_fn(|_| None),
            held: 0,
            spill: Vec::new(),
        }
    }

    /// A stack holding `first`.
    #[must_use]
    pub fn with(first: T) -> Self {
        let mut stack = Self::new();
        stack.push(first);
        stack
    }

    /// Push `value` on top.
    pub fn push(&mut self, value: T) {
        if self.held < N {
            self.inline[self.held] = Some(value);
            self.held += 1;
        } else {
            self.spill.push(value);
        }
    }

    /// Push after fallibly reserving any required spill storage.
    ///
    /// # Errors
    ///
    /// Returns the allocator's refusal before changing the work list.
    pub fn try_push(&mut self, value: T) -> Result<(), std::collections::TryReserveError> {
        if self.held == N {
            self.spill.try_reserve(1)?;
        }
        self.push(value);
        Ok(())
    }

    /// Push through the caller's exact physical spill admission.
    ///
    /// Inline entries keep the ordinary work-list path. Spill growth uses the
    /// shared native Memory body and preserves the original entries on refusal.
    ///
    /// # Errors
    /// Returns the original storage, layout or allocator refusal.
    pub fn try_push_admitted<S: crate::allocation::Admission + ?Sized>(
        &mut self,
        value: T,
        memory: &mut crate::allocation::Memory<'_, S>,
    ) -> Result<(), crate::allocation::StorageError> {
        if self.held == N {
            memory.push(&mut self.spill, value)?;
        } else {
            self.push(value);
        }
        Ok(())
    }

    /// Destroy entries and the actual spill allocation before shrinking its grant.
    ///
    /// Element payloads retain their own independent native admission.
    ///
    /// # Errors
    /// Returns the original caller's shrink refusal or layout overflow.
    pub fn release_admitted<S: crate::allocation::Admission + ?Sized>(
        self,
        memory: &mut crate::allocation::Memory<'_, S>,
    ) -> Result<(), crate::allocation::StorageError> {
        let Self { inline, spill, .. } = self;
        drop(inline);
        memory.release_vec(spill)
    }

    /// Heap spill capacity, excluding the inline entries.
    #[must_use]
    pub fn heap_capacity(&self) -> usize {
        self.spill.capacity()
    }

    /// Reserve an exact spill capacity after its owner admits the replacement
    /// layout. Existing inline entries never move into the heap.
    ///
    /// # Errors
    /// Returns the actual allocator refusal before changing entries.
    pub fn try_reserve_heap_exact(
        &mut self,
        capacity: usize,
    ) -> Result<(), std::collections::TryReserveError> {
        if capacity > self.spill.capacity() {
            self.spill.try_reserve_exact(capacity - self.spill.len())?;
        }
        Ok(())
    }

    /// Reserve the spill through the original exact physical account.
    ///
    /// # Errors
    /// Returns checked layout, admission or native allocator refusal.
    pub fn try_reserve_heap_admitted<S: crate::allocation::Admission + ?Sized>(
        &mut self,
        capacity: usize,
        memory: &mut crate::allocation::Memory<'_, S>,
    ) -> Result<(), crate::allocation::StorageError> {
        memory.reserve(&mut self.spill, capacity)
    }

    /// Exact new and previous spill layouts for the next push.
    ///
    /// `None` means the next entry fits in the original inline or heap slots.
    /// The calculation uses the same capacity law as native [`Self::try_push_admitted`].
    /// # Errors
    /// Returns checked length, capacity or layout overflow before allocation.
    pub fn insertion_layout(
        &self,
    ) -> Result<Option<(usize, usize)>, crate::allocation::StorageError> {
        use crate::allocation::{StorageError, growth_capacity};
        if self.held < N || self.spill.len() < self.spill.capacity() {
            return Ok(None);
        }
        let required = self
            .spill
            .len()
            .checked_add(1)
            .ok_or(StorageError::SizeOverflow)?;
        let capacity = growth_capacity::<T>(self.spill.capacity(), required)?;
        let next = core::alloc::Layout::array::<T>(capacity)
            .map_err(|_| StorageError::SizeOverflow)?
            .size();
        let previous = core::alloc::Layout::array::<T>(self.spill.capacity())
            .map_err(|_| StorageError::SizeOverflow)?
            .size();
        Ok(Some((next, previous)))
    }

    /// Read entries from the bottom, without copying or allocating.
    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &T> {
        self.inline[..self.held]
            .iter()
            .map(|slot| slot.as_ref().expect("slots below held are occupied"))
            .chain(self.spill.iter())
    }

    /// Take the top entry, or `None` when the stack is empty.
    pub fn pop(&mut self) -> Option<T> {
        if let Some(value) = self.spill.pop() {
            return Some(value);
        }
        self.held = self.held.checked_sub(1)?;
        self.inline[self.held].take()
    }

    /// How many entries the stack holds.
    #[must_use]
    pub fn len(&self) -> usize {
        self.held + self.spill.len()
    }

    /// Whether the stack holds nothing.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.held == 0
    }

    /// The top entry.
    pub fn top_mut(&mut self) -> Option<&mut T> {
        if let Some(top) = self.spill.last_mut() {
            return Some(top);
        }
        self.held
            .checked_sub(1)
            .and_then(|top| self.inline[top].as_mut())
    }

    /// The entry at `index` from the bottom, which the caller knows exists.
    fn slot(&mut self, index: usize) -> &mut T {
        if index < N {
            self.inline[index]
                .as_mut()
                .expect("an occupied slot below the stack's length")
        } else {
            &mut self.spill[index - N]
        }
    }

    /// Reverse the order of the top `count` entries: what was pushed in order pops
    /// in the same order.
    ///
    /// # Panics
    ///
    /// When `count` exceeds [`Self::len`].
    pub fn reverse_top(&mut self, count: usize) {
        let len = self.len();
        let (mut low, mut high) = (len - count, len);
        while low + 1 < high {
            high -= 1;
            if high < N {
                self.inline.swap(low, high);
            } else if low >= N {
                self.spill.swap(low - N, high - N);
            } else {
                let lower = self.inline[low]
                    .take()
                    .expect("an occupied slot below the stack's length");
                let upper = core::mem::replace(&mut self.spill[high - N], lower);
                self.inline[low] = Some(upper);
            }
            low += 1;
        }
    }

    /// Replace the entry at `index` from the bottom.
    ///
    /// # Panics
    ///
    /// When `index` is not below [`Self::len`].
    pub fn set(&mut self, index: usize, value: T) {
        *self.slot(index) = value;
    }
}

impl<T, const N: usize> Extend<T> for WorkList<T, N> {
    /// Push every entry, in order.
    fn extend<I: IntoIterator<Item = T>>(&mut self, values: I) {
        for value in values {
            self.push(value);
        }
    }
}

/// A value that a [`Nested`] box drops without recursing.
///
/// A recursive type owns its children through [`Nested`] boxes, and the
/// compiler's drop glue for it would recurse once per level. Instead the box
/// hands the value it owns to [`Dismantle::dismantle`], which takes the nested
/// values apart over a work list, so no drop recurses however deep the value.
pub trait Dismantle: Sized {
    /// Drop `node` and everything it nests, over a work list: take each nested
    /// box's value out ([`Nested::take`]) before its owner goes.
    fn dismantle(node: Box<Self>);
}

/// Child-slot access for allocation-free destruction through existing boxes.
/// Both selectors borrow slots inside the live node: next_child selects the
/// first populated child; last_child selects the most recently emptied child.
pub trait DismantleTree: Dismantle {
    /// The next owned child, or None after every child has been removed.
    fn next_child(&mut self) -> Option<&mut Nested<Self>>;
    /// The most recently removed child carrying the ancestor continuation.
    fn last_child(&mut self) -> Option<&mut Nested<Self>>;
}

/// Dismantle existing nested boxes without a destructor worklist allocation.
/// The emptied child stores the older ancestor while the loop owns the parent.
/// Every continuation is removed before ordinary drop; no cycle survives.
pub fn dismantle_tree<T: DismantleTree>(node: Box<T>) {
    dismantle_owned(DismantlingBox(node));
}

/// Destructive child/ancestor access using only a node's existing vacant slots.
/// An implementation removes one child, stores an older parent in the vacancy,
/// and recovers that continuation when resumed. No link may survive normal drop.
pub trait DismantleOwned: Sized {
    /// Remove the next owned child, leaving its slot available for a parent.
    fn take_child(&mut self) -> Option<Self>;
    /// Store the older ancestor in the most recently evacuated child slot.
    fn store_parent(&mut self, parent: Option<Self>);
    /// Remove that continuation before the node resumes normal destruction.
    fn take_parent(&mut self) -> Option<Self>;
}

/// The one allocation-free iterative destruction loop for existing owned trees.
pub fn dismantle_owned<T: DismantleOwned>(mut node: T) {
    let mut parent = None;
    loop {
        if let Some(child) = node.take_child() {
            node.store_parent(parent.take());
            parent = Some(node);
            node = child;
            continue;
        }
        drop(node);
        let Some(mut resumed) = parent.take() else {
            break;
        };
        parent = resumed.take_parent();
        node = resumed;
    }
}

/// Destroy a tree whose child storage is an existing vector, using that
/// vector's evacuated last slot for each ancestor continuation. `take_children`
/// leaves the node with no owned child vector; `from_children` constructs only
/// the inline node around that original vector. Neither callback allocates.
/// Empty constructed child vectors are continuation sentinels, while every
/// saved ancestor contains its own continuation slot.
pub fn dismantle_vec_tree<T, C, F>(children: Vec<T>, take_children: C, from_children: F)
where
    C: FnMut(&mut T) -> Option<Vec<T>>,
    F: Fn(Vec<T>) -> T,
{
    struct Hooks<C, F> {
        take: core::cell::RefCell<C>,
        make: F,
    }
    struct Node<'a, T, C, F> {
        value: T,
        hooks: &'a Hooks<C, F>,
    }
    impl<T, C, F> DismantleOwned for Node<'_, T, C, F>
    where
        C: FnMut(&mut T) -> Option<Vec<T>>,
        F: Fn(Vec<T>) -> T,
    {
        fn take_child(&mut self) -> Option<Self> {
            let mut children = (self.hooks.take.borrow_mut())(&mut self.value)?;
            let child = children.pop();
            self.value = (self.hooks.make)(children);
            child.map(|value| Self {
                value,
                hooks: self.hooks,
            })
        }
        fn store_parent(&mut self, parent: Option<Self>) {
            let mut children = (self.hooks.take.borrow_mut())(&mut self.value)
                .expect("a vector child was removed from this node");
            let value = parent.map_or_else(|| (self.hooks.make)(Vec::new()), |parent| parent.value);
            // take_child vacated one original slot before entering this method.
            assert!(children.len() < children.capacity());
            children.push(value);
            self.value = (self.hooks.make)(children);
        }
        fn take_parent(&mut self) -> Option<Self> {
            let mut children = (self.hooks.take.borrow_mut())(&mut self.value)
                .expect("a resumed vector node owns its continuation");
            let mut value = children.pop().expect("the original continuation slot");
            self.value = (self.hooks.make)(children);
            let continuation = (self.hooks.take.borrow_mut())(&mut value)
                .expect("an ancestor or empty sentinel is a vector node");
            if continuation.is_empty() {
                None
            } else {
                Some(Self {
                    value: (self.hooks.make)(continuation),
                    hooks: self.hooks,
                })
            }
        }
    }
    let hooks = Hooks {
        take: core::cell::RefCell::new(take_children),
        make: from_children,
    };
    let value = (hooks.make)(children);
    dismantle_owned(Node {
        value,
        hooks: &hooks,
    });
}

struct DismantlingBox<T: DismantleTree>(Box<T>);

impl<T: DismantleTree> DismantleOwned for DismantlingBox<T> {
    fn take_child(&mut self) -> Option<Self> {
        self.0
            .next_child()
            .map(|slot| Self(slot.take().expect("selected a populated dismantling child")))
    }
    fn store_parent(&mut self, parent: Option<Self>) {
        self.0
            .last_child()
            .expect("removed a child")
            .set_dismantle_parent(parent.map(|node| node.0));
    }
    fn take_parent(&mut self) -> Option<Self> {
        self.0
            .last_child()
            .expect("the resumed node removed a child")
            .take_dismantle_parent()
            .map(Self)
    }
}

/// One boxed nested value of a recursive type — a triple term's component, an
/// operator's operand — whose drop takes the nesting apart over a work list
/// ([`Dismantle`]) instead of recursing.
///
/// Reads like a `Box<T>`: it dereferences to the value, is built with
/// [`Nested::new`] or `T::into()`, and is taken apart with [`Nested::into_inner`].
/// `Clone`, `==`, ordering, `Hash` and `Debug` are the value's own. The drop
/// lives on this box rather than on the recursive type because a type that
/// implements `Drop` cannot be destructured by value, and matching a node by
/// value to move its fields out is how every consumer takes one apart: what that
/// moves out is a box, whose drop — or [`Nested::into_inner`] — takes over.
pub struct Nested<T: Dismantle, C = Box<T>>(Option<Box<T>>, Option<C>);

impl<T: Dismantle, C> Nested<T, C> {
    /// Box `value` as a nested value.
    #[must_use]
    pub fn new(value: T) -> Self {
        Self::from(Box::new(value))
    }

    /// The value, unboxed.
    #[must_use]
    pub fn into_inner(mut self) -> T {
        *self.take_box()
    }

    /// The value, still boxed.
    #[must_use]
    pub fn into_box(mut self) -> Box<T> {
        self.take_box()
    }

    /// The boxed value, taken out by a [`Dismantle`] walk that is dropping this
    /// box's owner; `None` once taken. A taken box is never read again: it only
    /// drops, as nothing.
    pub fn take(&mut self) -> Option<Box<T>> {
        self.0.take()
    }

    /// Whether a dismantling walk has already removed this child.
    #[must_use]
    pub const fn is_taken(&self) -> bool {
        self.0.is_none()
    }

    /// The vacant edge's continuation storage for a destructive walk.
    /// This storage must be empty again before ordinary destruction.
    ///
    /// # Panics
    /// Panics if the owning child has not been evacuated first.
    pub fn dismantle_continuation(&mut self) -> &mut Option<C> {
        assert!(
            self.0.is_none(),
            "a continuation requires an evacuated child"
        );
        &mut self.1
    }

    /// Admit the exact boxed payload layout before fallible construction.
    /// The caller retains this memory's original grant with the returned tree.
    ///
    /// # Errors
    /// Returns layout, admission or physical allocation refusal.
    pub fn try_new<S: crate::allocation::Admission + ?Sized>(
        value: T,
        memory: &mut crate::allocation::Memory<'_, S>,
    ) -> Result<Self, crate::allocation::StorageError> {
        memory.boxed(value).map(Self::from)
    }

    fn take_box(&mut self) -> Box<T> {
        self.0
            .take()
            .expect("a nested box is emptied only while it is dropped")
    }

    fn get(&self) -> &T {
        self.0
            .as_deref()
            .expect("a nested box is emptied only while it is dropped")
    }
}

impl<T: Dismantle, C> Drop for Nested<T, C> {
    fn drop(&mut self) {
        assert!(
            self.1.is_none(),
            "a dismantling continuation must be removed before drop"
        );
        if let Some(node) = self.0.take() {
            T::dismantle(node);
        }
    }
}

impl<T: Dismantle, C> core::ops::Deref for Nested<T, C> {
    type Target = T;

    fn deref(&self) -> &T {
        self.get()
    }
}

impl<T: Dismantle, C> core::ops::DerefMut for Nested<T, C> {
    fn deref_mut(&mut self) -> &mut T {
        self.0
            .as_deref_mut()
            .expect("a nested box is emptied only while it is dropped")
    }
}

impl<T: Dismantle, C> AsRef<T> for Nested<T, C> {
    fn as_ref(&self) -> &T {
        self.get()
    }
}

impl<T: Dismantle, C> AsMut<T> for Nested<T, C> {
    fn as_mut(&mut self) -> &mut T {
        self
    }
}

impl<T: Dismantle, C> core::borrow::Borrow<T> for Nested<T, C> {
    fn borrow(&self) -> &T {
        self.get()
    }
}

impl<T: Dismantle, C> From<T> for Nested<T, C> {
    fn from(value: T) -> Self {
        Self::new(value)
    }
}

impl<T: Dismantle, C> From<Box<T>> for Nested<T, C> {
    fn from(value: Box<T>) -> Self {
        Self(Some(value), None)
    }
}

impl<T: Dismantle + Clone, C> Clone for Nested<T, C> {
    fn clone(&self) -> Self {
        Self::new(self.get().clone())
    }
}

impl<T: Dismantle + PartialEq, C> PartialEq for Nested<T, C> {
    fn eq(&self, other: &Self) -> bool {
        self.get() == other.get()
    }
}

impl<T: Dismantle + Eq, C> Eq for Nested<T, C> {}

impl<T: Dismantle + PartialOrd, C> PartialOrd for Nested<T, C> {
    fn partial_cmp(&self, other: &Self) -> Option<core::cmp::Ordering> {
        self.get().partial_cmp(other.get())
    }
}

impl<T: Dismantle + Ord, C> Ord for Nested<T, C> {
    fn cmp(&self, other: &Self) -> core::cmp::Ordering {
        self.get().cmp(other.get())
    }
}

impl<T: Dismantle + core::hash::Hash, C> core::hash::Hash for Nested<T, C> {
    fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
        self.get().hash(state);
    }
}

impl<T: Dismantle + fmt::Debug, C> fmt::Debug for Nested<T, C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.get().fmt(f)
    }
}

impl<T: Dismantle> Nested<T> {
    /// Store an ancestor in an evacuated homogeneous child edge.
    ///
    /// # Panics
    /// Panics if either the child or its continuation slot is populated.
    pub fn set_dismantle_parent(&mut self, parent: Option<Box<T>>) {
        let slot = self.dismantle_continuation();
        assert!(slot.is_none(), "dismantling links require an empty slot");
        *slot = parent;
    }

    /// Remove the homogeneous continuation before ordinary destruction.
    ///
    /// # Panics
    /// Panics if the owning child has not been evacuated first.
    pub fn take_dismantle_parent(&mut self) -> Option<Box<T>> {
        self.dismantle_continuation().take()
    }
}

/// One token of a value's `Debug` script: what `#[derive(Debug)]` prints for one
/// node, with each nested value left as a [`Tok::Node`] of its own.
#[derive(Clone, Copy, Debug)]
pub enum Tok<N, L> {
    /// A struct or struct-like variant opens: its name.
    Struct(&'static str),
    /// A field of the open struct: its name. Its value follows.
    Field(&'static str),
    /// The open struct closes.
    EndStruct,
    /// A tuple or tuple-like variant opens: its name, empty for a bare tuple.
    Tuple(&'static str),
    /// The open tuple closes.
    EndTuple,
    /// A fieldless variant.
    Unit(&'static str),
    /// A list of this many entries opens. `Debug` does not print the count; a
    /// walk that hashes or compares a script reads it.
    List(usize),
    /// The open list closes.
    EndList,
    /// A leaf, written with its own `Debug` in the form being printed.
    Leaf(L),
    /// A nested value, read as its own script when it is reached.
    Node(N),
}

/// Write `root`'s script into `f`, in the form `f` asks for (`{:?}` or `{:#?}`).
///
/// `script` pushes the tokens of one node onto the pending stack in reading
/// order; each [`Tok::Node`] is expanded the moment it is popped, so the walk
/// costs heap and never stack. This is the one writer of the derive's `Debug`
/// form, so every hand-written iterative `Debug` in the workspace prints the
/// bytes the derive would.
///
/// # Errors
///
/// What `f` returns.
///
/// # Panics
///
/// When the script is unbalanced: a field outside a struct, or a close with
/// nothing open.
pub fn write_debug<N, L: fmt::Debug, const K: usize>(
    f: &mut fmt::Formatter<'_>,
    root: N,
    mut script: impl FnMut(N, &mut WorkList<Tok<N, L>, K>),
) -> fmt::Result {
    write_debug_with(
        f,
        root,
        |node, pending, _| {
            script(node, pending);
            Ok(())
        },
        render_debug_leaf,
        &mut crate::allocation::Memory::new(&mut crate::allocation::Resident),
        false,
    )
    .map_err(|_| fmt::Error)
}
fn render_debug_leaf<L: fmt::Debug>(leaf: L, out: &mut Pad<'_, '_>) -> fmt::Result {
    if out.pretty {
        write!(out, "{leaf:#?}")
    } else {
        write!(out, "{leaf:?}")
    }
}

/// Failure in native Debug presentation, retaining physical refusal separately.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DebugWriteError {
    /// The output formatter failed.
    Format(fmt::Error),
    /// Original work-list storage could not be grown.
    Storage(crate::allocation::StorageError),
}
impl thin_rust_error::StructuredError for DebugWriteError {
    thin_rust_error::error_visit! {
        Format(cause) => "debug-format" { "cause" => Cause(cause) },
        Storage(cause) => "debug-storage" { "cause" => Cause(cause) },
    }
}
thin_rust_error::variant_from!(DebugWriteError {
    Format(fmt::Error),
    Storage(crate::allocation::StorageError),
});

/// Write the same derive-compatible bytes through original native storage.
///
/// # Errors
/// Returns a formatter failure or the first physical work-list refusal.
pub fn write_debug_with_memory<
    N,
    L: fmt::Debug,
    const K: usize,
    S: crate::allocation::Admission + ?Sized,
>(
    f: &mut fmt::Formatter<'_>,
    root: N,
    script: impl FnMut(
        N,
        &mut WorkList<Tok<N, L>, K>,
        &mut crate::allocation::Memory<'_, S>,
    ) -> Result<(), crate::allocation::StorageError>,
    memory: &mut crate::allocation::Memory<'_, S>,
) -> Result<(), DebugWriteError> {
    write_debug_with(f, root, script, render_debug_leaf, memory, true)
}

/// The sole traversal and container writer; each entry supplies only its leaves,
/// written at the current position of the indenting writer.
fn write_debug_with<N, L, const K: usize, S: crate::allocation::Admission + ?Sized>(
    f: &mut fmt::Formatter<'_>,
    root: N,
    mut script: impl FnMut(
        N,
        &mut WorkList<Tok<N, L>, K>,
        &mut crate::allocation::Memory<'_, S>,
    ) -> Result<(), crate::allocation::StorageError>,
    mut render_leaf: impl FnMut(L, &mut Pad<'_, '_>) -> fmt::Result,
    memory: &mut crate::allocation::Memory<'_, S>,
    admitted_stack: bool,
) -> Result<(), DebugWriteError> {
    let pretty = f.alternate();
    let mut out = Pad {
        f,
        pretty,
        depth: 0,
        line_start: false,
    };
    let mut stack: WorkList<Tok<N, L>, K> = WorkList::new();
    if admitted_stack {
        stack.try_push_admitted(Tok::Node(root), memory)?;
    } else {
        stack.push(Tok::Node(root));
    }
    let mut open: WorkList<Open, 16> = WorkList::new();
    while let Some(tok) = stack.pop() {
        match tok {
            Tok::Node(node) => {
                // The node's script replaces its token, reversed so that its first
                // token is popped next.
                let before = stack.len();
                script(node, &mut stack, memory)?;
                stack.reverse_top(stack.len() - before);
            }
            Tok::Struct(name) => out.open(&mut open, name, OpenKind::Struct, memory)?,
            Tok::Tuple(name) => out.open(
                &mut open,
                name,
                OpenKind::Tuple {
                    bare: name.is_empty(),
                },
                memory,
            )?,
            Tok::List(_) => out.open(&mut open, "[", OpenKind::List, memory)?,
            Tok::Field(name) => {
                let container = open
                    .top_mut()
                    .expect("a field is written inside its struct");
                if pretty {
                    if container.entries == 0 {
                        out.write_str(" {\n")?;
                        out.depth += 1;
                    }
                } else {
                    out.write_str(if container.entries == 0 { " { " } else { ", " })?;
                }
                container.entries += 1;
                out.write_str(name)?;
                out.write_str(": ")?;
            }
            Tok::EndStruct | Tok::EndTuple | Tok::EndList => {
                let container = open.pop().expect("a container closes after it opens");
                out.close(container)?;
                out.end(&open)?;
            }
            Tok::Unit(name) => {
                out.begin(&mut open)?;
                out.write_str(name)?;
                out.end(&open)?;
            }
            Tok::Leaf(leaf) => {
                out.begin(&mut open)?;
                render_leaf(leaf, &mut out)?;
                out.end(&open)?;
            }
        }
    }
    if admitted_stack {
        stack.release_admitted(memory)?;
    } else {
        drop(stack);
    }
    open.release_admitted(memory)?;
    Ok(())
}

/// Writes into a formatter, indenting every line after the first by four spaces per
/// open pretty-printed container — what nesting the standard library's `PadAdapter`
/// once per level produces.
struct Pad<'f, 'g> {
    f: &'f mut fmt::Formatter<'g>,
    pretty: bool,
    depth: usize,
    line_start: bool,
}

impl fmt::Write for Pad<'_, '_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for piece in s.split_inclusive('\n') {
            self.indent()?;
            self.line_start = piece.ends_with('\n');
            self.f.write_str(piece)?;
        }
        Ok(())
    }
}

impl<'g> Pad<'_, 'g> {
    /// Write the indentation a pending line start owes, before the next byte.
    fn indent(&mut self) -> fmt::Result {
        if self.line_start {
            self.line_start = false;
            for _ in 0..self.depth {
                self.f.write_str("    ")?;
            }
        }
        Ok(())
    }

    /// The caller's own formatter at the current position, for a value whose
    /// output contains no line break: every option it carries applies unchanged.
    fn formatter(&mut self) -> Result<&mut fmt::Formatter<'g>, fmt::Error> {
        self.indent()?;
        Ok(&mut *self.f)
    }
}

/// A container open in [`write_debug`]: what it is and how many entries it holds
/// so far.
#[derive(Clone, Copy)]
struct Open {
    kind: OpenKind,
    entries: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OpenKind {
    Struct,
    Tuple { bare: bool },
    List,
}

impl Pad<'_, '_> {
    /// A container starts as a value of the innermost open one: write what
    /// separates it, then its opening (`name` for a struct or tuple, `[` for a list).
    fn open<S: crate::allocation::Admission + ?Sized>(
        &mut self,
        open: &mut WorkList<Open, 16>,
        opening: &str,
        kind: OpenKind,
        memory: &mut crate::allocation::Memory<'_, S>,
    ) -> Result<(), DebugWriteError> {
        self.begin(open)?;
        self.write_str(opening)?;
        open.try_push_admitted(Open { kind, entries: 0 }, memory)?;
        Ok(())
    }

    /// A value starts inside the innermost open container: write what separates it
    /// from the entry before it.
    fn begin(&mut self, open: &mut WorkList<Open, 16>) -> fmt::Result {
        let Some(container) = open.top_mut() else {
            return Ok(());
        };
        match container.kind {
            // The field token already wrote the separator and the name.
            OpenKind::Struct => return Ok(()),
            OpenKind::Tuple { .. } => {
                if self.pretty {
                    if container.entries == 0 {
                        self.write_str("(\n")?;
                        self.depth += 1;
                    }
                } else {
                    self.write_str(if container.entries == 0 { "(" } else { ", " })?;
                }
            }
            OpenKind::List => {
                if self.pretty {
                    if container.entries == 0 {
                        self.write_str("\n")?;
                        self.depth += 1;
                    }
                } else if container.entries > 0 {
                    self.write_str(", ")?;
                }
            }
        }
        container.entries += 1;
        Ok(())
    }

    /// Close `container`, which has just been popped.
    fn close(&mut self, container: Open) -> fmt::Result {
        match container.kind {
            OpenKind::Struct if container.entries > 0 => {
                if self.pretty {
                    self.depth -= 1;
                    self.write_str("}")
                } else {
                    self.write_str(" }")
                }
            }
            OpenKind::Tuple { bare } if container.entries > 0 => {
                if self.pretty {
                    self.depth -= 1;
                } else if container.entries == 1 && bare {
                    self.write_str(",")?;
                }
                self.write_str(")")
            }
            OpenKind::Struct | OpenKind::Tuple { .. } => Ok(()),
            OpenKind::List => {
                if self.pretty && container.entries > 0 {
                    self.depth -= 1;
                }
                self.write_str("]")
            }
        }
    }

    /// A value inside an open container has ended.
    fn end(&mut self, open: &WorkList<Open, 16>) -> fmt::Result {
        if self.pretty && !open.is_empty() {
            self.write_str(",\n")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use core::fmt;

    use super::{Dismantle, Nested, Tok, WorkList, write_debug};

    #[test]
    fn it_pops_in_reverse_push_order_across_the_spill() {
        let mut stack: WorkList<usize, 3> = WorkList::new();
        for i in 0..10 {
            stack.push(i);
        }
        assert_eq!(stack.len(), 10);
        let popped: Vec<_> = core::iter::from_fn(|| stack.pop()).collect();
        assert_eq!(popped, (0..10).rev().collect::<Vec<_>>());
        assert!(stack.is_empty());
        assert!(stack.pop().is_none());
    }

    #[test]
    fn reversing_the_top_crosses_the_inline_boundary() {
        for pushed in 0..9 {
            for count in 0..=pushed {
                let mut stack: WorkList<usize, 4> = WorkList::new();
                stack.extend(0..pushed);
                stack.reverse_top(count);
                let popped: Vec<_> = core::iter::from_fn(|| stack.pop()).collect();
                let mut expected: Vec<_> = (0..pushed).collect();
                expected[pushed - count..].reverse();
                expected.reverse();
                assert_eq!(popped, expected, "pushed {pushed}, reversed {count}");
            }
        }
    }

    #[test]
    fn set_replaces_an_entry_in_either_storage() {
        let mut stack: WorkList<usize, 2> = WorkList::new();
        stack.extend(0..4);
        stack.set(1, 10);
        stack.set(3, 30);
        let popped: Vec<_> = core::iter::from_fn(|| stack.pop()).collect();
        assert_eq!(popped, [30, 2, 10, 0]);
    }

    #[test]
    fn top_mut_reaches_the_top_in_either_storage() {
        let mut stack: WorkList<usize, 2> = WorkList::with(1);
        *stack.top_mut().expect("one entry") += 10;
        stack.extend([2, 3]);
        *stack.top_mut().expect("three entries") += 30;
        let popped: Vec<_> = core::iter::from_fn(|| stack.pop()).collect();
        assert_eq!(popped, [33, 2, 11]);
        assert!(stack.top_mut().is_none());
    }

    /// A linked chain whose links are [`Nested`] boxes, dismantled over a work list.
    #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
    enum Chain {
        End,
        Link(Nested<Self>),
    }

    impl Dismantle for Chain {
        fn dismantle(node: Box<Self>) {
            let mut work = vec![node];
            while let Some(mut node) = work.pop() {
                if let Self::Link(next) = &mut *node
                    && let Some(next) = next.take()
                {
                    work.push(next);
                }
            }
        }
    }

    #[test]
    fn a_nested_box_reads_like_the_value_it_owns() {
        let chain = Chain::Link(Nested::new(Chain::End));
        let Chain::Link(link) = &chain else {
            unreachable!("built as a link")
        };
        assert_eq!(**link, Chain::End);
        assert_eq!(link.as_ref(), &Chain::End);
        assert_eq!(chain.clone(), chain);
        assert_eq!(format!("{chain:?}"), "Link(End)");
        assert!(Chain::End < chain);
        let owned: Nested<Chain> = Nested::from(Box::new(Chain::End));
        assert_eq!(owned.clone().into_inner(), Chain::End);
        assert_eq!(*owned.into_box(), Chain::End);
    }

    /// A chain a hundred thousand links long drops on a thread whose whole stack is
    /// 256 KiB.
    #[test]
    fn a_hundred_thousand_link_chain_drops_on_a_256_kib_thread() {
        purrdf_stack::on_stack(256 * 1024, || {
            let mut chain = Chain::End;
            for _ in 0..100_000 {
                chain = Chain::Link(Nested::new(chain));
            }
            drop(chain);
        })
        .expect("a 256 KiB stack thread runs the drop");
    }

    /// Every shape the writer prints, with the compiler's own `Debug` as the oracle.
    #[derive(Debug)]
    #[allow(
        dead_code,
        reason = "the fields exist to be printed by the derived `Debug`, which dead-code \
                  analysis does not count as a read"
    )]
    enum Derived {
        Unit,
        Leaf(u8),
        Named { left: Box<Self>, right: Box<Self> },
        Bare((Box<Self>,)),
        Many(Vec<Self>),
        Empty {},
        Text(&'static str),
    }

    /// The same tree, printed through [`write_debug`].
    struct Scripted<'a>(&'a Derived);

    impl fmt::Debug for Scripted<'_> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write_debug(
                f,
                self.0,
                |node, out: &mut WorkList<Tok<&Derived, &dyn fmt::Debug>, 4>| match node {
                    Derived::Unit => out.push(Tok::Unit("Unit")),
                    Derived::Leaf(value) => {
                        out.extend([
                            Tok::Tuple("Leaf"),
                            Tok::Leaf(value as &dyn fmt::Debug),
                            Tok::EndTuple,
                        ]);
                    }
                    Derived::Named { left, right } => out.extend([
                        Tok::Struct("Named"),
                        Tok::Field("left"),
                        Tok::Node(&**left),
                        Tok::Field("right"),
                        Tok::Node(&**right),
                        Tok::EndStruct,
                    ]),
                    Derived::Bare((inner,)) => out.extend([
                        Tok::Tuple("Bare"),
                        Tok::Tuple(""),
                        Tok::Node(&**inner),
                        Tok::EndTuple,
                        Tok::EndTuple,
                    ]),
                    Derived::Many(items) => {
                        out.extend([Tok::Tuple("Many"), Tok::List(items.len())]);
                        out.extend(items.iter().map(Tok::Node));
                        out.extend([Tok::EndList, Tok::EndTuple]);
                    }
                    Derived::Empty {} => out.extend([Tok::Struct("Empty"), Tok::EndStruct]),
                    Derived::Text(text) => {
                        out.extend([
                            Tok::Tuple("Text"),
                            Tok::Leaf(text as &dyn fmt::Debug),
                            Tok::EndTuple,
                        ]);
                    }
                },
            )
        }
    }

    fn fixtures() -> Vec<Derived> {
        vec![
            Derived::Unit,
            Derived::Leaf(7),
            Derived::Empty {},
            Derived::Text("a \"quoted\"\nline"),
            Derived::Many(Vec::new()),
            Derived::Many(vec![Derived::Unit, Derived::Leaf(1)]),
            Derived::Bare((Box::new(Derived::Leaf(2)),)),
            Derived::Named {
                left: Box::new(Derived::Many(vec![Derived::Empty {}])),
                right: Box::new(Derived::Bare((Box::new(Derived::Unit),))),
            },
        ]
    }

    #[test]
    fn the_writer_prints_what_the_derive_prints_in_both_forms() {
        for fixture in fixtures() {
            assert_eq!(format!("{:?}", Scripted(&fixture)), format!("{fixture:?}"));
            assert_eq!(
                format!("{:#?}", Scripted(&fixture)),
                format!("{fixture:#?}")
            );
        }
    }

    /// A tree a hundred thousand levels deep prints on a thread whose whole stack is
    /// 256 KiB.
    #[test]
    fn a_hundred_thousand_level_tree_prints_on_a_256_kib_thread() {
        const DEPTH: usize = 100_000;
        purrdf_stack::on_stack(256 * 1024, || {
            let mut tree = Derived::Leaf(0);
            for _ in 0..DEPTH {
                tree = Derived::Many(vec![tree]);
            }
            let plain = format!("{:?}", Scripted(&tree));
            assert_eq!(
                plain.len(),
                "Many([".len() * DEPTH + "Leaf(0)".len() + "])".len() * DEPTH
            );
            let mut work = vec![tree];
            while let Some(node) = work.pop() {
                if let Derived::Many(items) = node {
                    work.extend(items);
                }
            }
        })
        .expect("a 256 KiB stack thread runs the walk");
    }
}
