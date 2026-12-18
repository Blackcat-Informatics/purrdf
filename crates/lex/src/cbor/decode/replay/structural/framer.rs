// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use super::super::super::{ArgumentKind, argument_kind, long_simple};
use super::{DecodeCause, DecodeErrorKind, StructuralError, WalkError};

/// Progress while locating one CBOR item in a forward-only source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum StructuralAdvance {
    /// All supplied bytes belong to an unfinished item.
    InFlight,
    /// This item ended after this many bytes of the latest input slice.
    Complete(usize),
}

/// A structural head or borrowed string fragment from a forward CBOR walk.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub enum StructuralPart<'a> {
    /// Major type and decoded argument. An indefinite head has no argument.
    Head {
        /// The high three bits of the initial byte.
        major: u8,
        /// The head argument, before interpreting its major type.
        argument: Option<u64>,
        /// This head begins a direct member of the outermost array or map,
        /// after any leading tags. Each map key and value is one member.
        outer_member: bool,
    },
    /// Bytes belonging to a definite byte or text string, possibly one chunk
    /// of an indefinite string. The walk leaves text validation to the caller.
    StringBytes(&'a [u8]),
}

#[derive(Clone, Copy, Debug)]
enum Indefinite {
    String(u8),
    Array,
    Map { expects_value: bool },
}

#[derive(Debug)]
struct Scope {
    kind: Indefinite,
    outer: u128,
}

/// The outer collection is the only level whose member boundaries a visitor
/// needs. Nested definite collections share the framer's outstanding count.
#[derive(Debug)]
enum OuterCollection {
    Prefix,
    Definite(u128),
    Indefinite,
    Scalar,
}

impl OuterCollection {
    fn member(&mut self, major: u8, argument: Option<u64>, depth: usize, pending: u128) -> bool {
        match self {
            Self::Prefix => {
                *self = match (major, argument) {
                    (6, _) => Self::Prefix,
                    (4, Some(n)) => Self::Definite(u128::from(n)),
                    (5, Some(n)) => Self::Definite(2 * u128::from(n)),
                    (4 | 5, None) => Self::Indefinite,
                    _ => Self::Scalar,
                };
                false
            }
            Self::Definite(left) if depth == 0 && *left != 0 && pending == *left => {
                *left -= 1;
                true
            }
            Self::Indefinite => depth == 1 && pending == 0,
            _ => false,
        }
    }
}

#[derive(Debug, Default)]
struct Head {
    offset: u64,
    initial: u8,
    value: u64,
    remaining: u8,
}

/// Locate one encoded CBOR item across forward-only input slices.
///
/// The traversal retains heads and counts, with one stack entry for each
/// indefinite-length container. It interprets structure only. String bodies
/// need no UTF-8 or deterministic encoding check for delimitation.
#[derive(Debug)]
pub struct StructuralFramer {
    offset: u64,
    expecting: u128,
    body: u64,
    head: Head,
    open: Vec<Scope>,
    outer: OuterCollection,
}

/// A forward item framer that admits at most the specified CBOR item depth.
/// The root item has depth one. Tags and collection members have a child
/// depth. Indefinite string chunks and terminating breaks do not.
#[derive(Debug)]
pub struct BoundedStructuralFramer {
    framer: StructuralFramer,
    depth: Depth,
}

#[derive(Debug)]
struct Depth {
    limit: usize,
    parents: Vec<Option<u128>>,
}

impl Depth {
    fn accept(&mut self, major: u8, argument: Option<u64>, at: u64) -> Result<(), WalkError> {
        if let Some(Some(left)) = self.parents.last_mut() {
            *left -= 1;
        }
        let children = match (major, argument) {
            (4, Some(n)) => Some(u128::from(n)),
            (5, Some(n)) => Some(2 * u128::from(n)),
            (6, _) => Some(1),
            (2..=5, None) => None,
            _ => Some(0),
        };
        if children != Some(0) {
            self.parents.try_reserve(1).map_err(|cause| WalkError {
                cause: DecodeCause::Nesting(cause),
                offset: at,
            })?;
            self.parents.push(children);
        }
        self.finish();
        Ok(())
    }
    fn finish(&mut self) {
        while matches!(self.parents.last(), Some(Some(0))) {
            self.parents.pop();
        }
    }
}
impl BoundedStructuralFramer {
    /// Start at this absolute byte offset under an inclusive item depth limit.
    #[must_use]
    pub const fn new(offset: u64, limit: usize) -> Self {
        Self {
            framer: StructuralFramer::new(offset),
            depth: Depth {
                limit,
                parents: Vec::new(),
            },
        }
    }
    /// Absolute offset following the bytes examined, including on error.
    #[must_use]
    pub const fn offset(&self) -> u64 {
        self.framer.offset()
    }
    /// Reuse the allocation for the next top-level item.
    pub fn reset(&mut self, offset: u64) {
        self.framer.reset(offset);
        self.depth.parents.clear();
    }
    /// Reuse the allocation for the next top-level item under another limit.
    pub fn reset_with_limit(&mut self, offset: u64, limit: usize) {
        self.reset(offset);
        self.depth.limit = limit;
    }
    /// Advance as in [`Self::advance`], visiting heads and string fragments
    /// as [`StructuralFramer::advance_with`] does.
    ///
    /// # Errors
    /// Returns the same structural, depth and allocation errors as
    /// [`Self::advance`].
    pub fn advance_with<'a>(
        &mut self,
        bytes: &'a [u8],
        mut visit: impl FnMut(StructuralPart<'a>),
    ) -> Result<StructuralAdvance, StructuralError> {
        let consumed = self.framer.walk::<true>(
            bytes,
            |part| {
                visit(part);
                false
            },
            Some(&mut self.depth),
        )?;
        Ok(self.framer.progress(consumed))
    }
    /// Advance through one item, refusing the first over-depth initial byte
    /// before examining any other part of its head. Call [`Self::reset`]
    /// after an error or before starting the next top-level item.
    pub fn advance(&mut self, bytes: &[u8]) -> Result<StructuralAdvance, StructuralError> {
        let consumed = self
            .framer
            .walk::<false>(bytes, |_| false, Some(&mut self.depth))?;
        Ok(self.framer.progress(consumed))
    }
}

impl StructuralFramer {
    /// Start delimiting one item at the supplied absolute offset.
    #[must_use]
    pub const fn new(offset: u64) -> Self {
        Self {
            offset,
            expecting: 1,
            body: 0,
            head: Head {
                offset,
                initial: 0,
                value: 0,
                remaining: 0,
            },
            open: Vec::new(),
            outer: OuterCollection::Prefix,
        }
    }

    /// The next byte's absolute offset, including bytes read on an error.
    #[must_use]
    pub const fn offset(&self) -> u64 {
        self.offset
    }

    /// Start a new item at an absolute offset, reusing the scope allocation.
    pub fn reset(&mut self, offset: u64) {
        self.offset = offset;
        self.expecting = 1;
        self.body = 0;
        self.head = Head::default();
        self.open.clear();
        self.outer = OuterCollection::Prefix;
    }

    /// Advance through the bytes of one item, leaving any suffix untouched.
    ///
    /// Use [`Self::reset`] before starting another item.
    ///
    /// # Errors
    /// Returns the structural violation or the inability to retain its state.
    /// Use [`Self::reset`] to start again after an error.
    pub fn advance(&mut self, bytes: &[u8]) -> Result<StructuralAdvance, StructuralError> {
        let consumed = self.walk::<false>(bytes, |_| false, None)?;
        Ok(self.progress(consumed))
    }

    /// Advance as in [`Self::advance`], visiting heads and string fragments
    /// as they arrive. Breaks close containers without producing a head.
    /// Use this method from the first byte of the item to observe direct
    /// members. A later structural error can invalidate an observed prefix.
    ///
    /// # Errors
    /// Returns the same structural and allocation errors as [`Self::advance`].
    pub fn advance_with<'a>(
        &mut self,
        bytes: &'a [u8],
        mut visit: impl FnMut(StructuralPart<'a>),
    ) -> Result<StructuralAdvance, StructuralError> {
        let consumed = self.advance_until(bytes, |part| {
            visit(part);
            false
        })?;
        Ok(self.progress(consumed))
    }

    /// Visit fragments until the predicate accepts one, the item ends, or
    /// the supplied bytes run out. Returns the number of bytes consumed.
    /// Resume at that byte to finish delimiting the item. To observe direct
    /// members, use visiting methods for every slice from the item's first byte.
    ///
    /// # Errors
    /// Returns a structural or allocation failure in the consumed prefix.
    pub fn advance_until<'a>(
        &mut self,
        bytes: &'a [u8],
        stop: impl FnMut(StructuralPart<'a>) -> bool,
    ) -> Result<usize, StructuralError> {
        self.walk::<true>(bytes, stop, None)
    }

    fn progress(&self, consumed: usize) -> StructuralAdvance {
        if self.complete() {
            StructuralAdvance::Complete(consumed)
        } else {
            StructuralAdvance::InFlight
        }
    }

    fn walk<'a, const VISIT: bool>(
        &mut self,
        bytes: &'a [u8],
        mut stop: impl FnMut(StructuralPart<'a>) -> bool,
        mut depth: Option<&mut Depth>,
    ) -> Result<usize, StructuralError> {
        // Bytes following the completed item belong to its caller, even when
        // their own offsets would fall outside the source address space.
        let room = usize::try_from(u64::MAX - self.offset).unwrap_or(usize::MAX);
        let (bytes, excess) = bytes.split_at(room.min(bytes.len()));
        let mut consumed = 0;
        while consumed < bytes.len() {
            if self.complete() {
                return Ok(consumed);
            }
            if self.body != 0 {
                let count = self.body.min((bytes.len() - consumed) as u64);
                self.body -= count;
                self.offset += count;
                let stopped = stop(StructuralPart::StringBytes(
                    &bytes[consumed..consumed + count as usize],
                ));
                consumed += count as usize;
                if stopped {
                    return Ok(consumed);
                }
            } else {
                let byte = bytes[consumed];
                let at = self.offset;
                self.offset += 1;
                consumed += 1;
                let mut stopped = false;
                self.byte::<VISIT>(
                    byte,
                    at,
                    &mut |part| stopped = stop(part),
                    depth.as_deref_mut(),
                )?;
                if stopped {
                    return Ok(consumed);
                }
            }
        }
        if !self.complete() && !excess.is_empty() {
            Err(WalkError::new(DecodeErrorKind::TooLong, self.offset).into())
        } else {
            Ok(consumed)
        }
    }

    fn complete(&self) -> bool {
        self.expecting == 0 && self.open.is_empty() && self.body == 0
    }

    fn byte<'a, const VISIT: bool>(
        &mut self,
        byte: u8,
        at: u64,
        visit: &mut impl FnMut(StructuralPart<'a>),
        depth: Option<&mut Depth>,
    ) -> Result<(), WalkError> {
        if self.head.remaining != 0 {
            self.head.value = (self.head.value << 8) | u64::from(byte);
            self.head.remaining -= 1;
            if self.head.remaining != 0 {
                return Ok(());
            }
            let head = std::mem::take(&mut self.head);
            return self.accept::<VISIT>(head.initial, Some(head.value), head.offset, visit, depth);
        }
        let chunk = matches!(
            self.open.last(),
            Some(Scope {
                kind: Indefinite::String(_),
                ..
            })
        );
        if byte == 0xff {
            self.close(at)?;
            if let Some(d) = depth {
                d.parents.pop();
                d.finish();
            }
            return Ok(());
        }
        if let Some(d) = &depth
            && !chunk
            && d.parents.len() >= d.limit
        {
            return Err(WalkError::new(
                DecodeErrorKind::Depth { limit: d.limit },
                at,
            ));
        }
        let major = byte >> 5;
        if let Some(Scope {
            kind: Indefinite::String(expected),
            ..
        }) = self.open.last()
            && major != *expected
        {
            return Err(malformed(
                at,
                "an indefinite string's chunks must be strings of its own type",
            ));
        }
        match argument_kind(byte, at)? {
            ArgumentKind::Inline(value) => {
                self.accept::<VISIT>(byte, Some(value), at, visit, depth)
            }
            ArgumentKind::Following(remaining) => {
                self.head = Head {
                    offset: at,
                    initial: byte,
                    value: 0,
                    remaining,
                };
                Ok(())
            }
            ArgumentKind::Indefinite => self.accept::<VISIT>(byte, None, at, visit, depth),
        }
    }

    fn accept<'a, const VISIT: bool>(
        &mut self,
        initial: u8,
        argument: Option<u64>,
        at: u64,
        visit: &mut impl FnMut(StructuralPart<'a>),
        depth: Option<&mut Depth>,
    ) -> Result<(), WalkError> {
        if VISIT {
            let major = initial >> 5;
            visit(StructuralPart::Head {
                major,
                argument,
                outer_member: self
                    .outer
                    .member(major, argument, self.open.len(), self.expecting),
            });
        }
        if matches!(
            self.open.last(),
            Some(Scope {
                kind: Indefinite::String(_),
                ..
            })
        ) {
            self.body = argument
                .ok_or_else(|| malformed(at, "an indefinite string's chunks must be definite"))?;
            return Ok(());
        }
        if let Some(d) = depth {
            d.accept(initial >> 5, argument, at)?;
        }
        if self.expecting == 0 {
            // The walk returns at zero outstanding children with an empty stack.
            let scope = self
                .open
                .last_mut()
                .expect("an open container accepts another child");
            if let Indefinite::Map { expects_value } = &mut scope.kind {
                *expects_value = !*expects_value;
            }
            self.expecting = 1;
        }

        // A definite container adds its children to the outstanding count.
        // An indefinite container saves that count until it reaches a break.
        self.expecting -= 1;
        match (initial >> 5, argument) {
            (2 | 3, Some(length)) => self.body = length,
            (4, Some(count)) => self.expecting += u128::from(count),
            (5, Some(count)) => self.expecting += 2 * u128::from(count),
            (6, Some(_)) => self.expecting += 1,
            (7, Some(value)) if initial == 0xf8 => {
                long_simple(value, at)?;
            }
            (_, Some(_)) => {}
            (major @ (2 | 3), None) => self.open(Indefinite::String(major), at)?,
            (4, None) => self.open(Indefinite::Array, at)?,
            (5, None) => self.open(
                Indefinite::Map {
                    expects_value: false,
                },
                at,
            )?,
            (_, None) => {
                return Err(malformed(
                    at,
                    "only strings, arrays and maps have an indefinite length",
                ));
            }
        }
        Ok(())
    }

    fn open(&mut self, kind: Indefinite, offset: u64) -> Result<(), WalkError> {
        self.open.try_reserve(1).map_err(|cause| WalkError {
            cause: DecodeCause::Nesting(cause),
            offset,
        })?;
        let outer = core::mem::take(&mut self.expecting);
        self.open.push(Scope { kind, outer });
        Ok(())
    }

    fn close(&mut self, at: u64) -> Result<(), WalkError> {
        if self.expecting == 0
            && let Some(scope) = self.open.pop()
            && !matches!(
                scope.kind,
                Indefinite::Map {
                    expects_value: true
                }
            )
        {
            self.expecting = scope.outer;
            return Ok(());
        }
        Err(malformed(at, "a break outside an indefinite array or map"))
    }
}

fn malformed(at: u64, detail: &'static str) -> WalkError {
    WalkError::new(DecodeErrorKind::Malformed(detail), at)
}
