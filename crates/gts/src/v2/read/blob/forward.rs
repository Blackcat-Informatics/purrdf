// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use core::num::NonZeroU64;
use std::{fmt, io};

use purrdf_hash::blake3::Hasher;

pub use super::RecipeEntries;
use super::{
    ExternalBlob, Member, Pack, RecipeDeclaration, RecipeKind, UnitDeclaration, UnitKind,
    read_external,
};
use crate::FastMap;
use crate::v2::fields::Fields;
use crate::v2::rdf::UNIT_CONTEXT;
use crate::v2::{FrameType, MalformedReason, ReadFailure, ValueName, WireError};

/// Declaration and unit evidence available during forward access.
#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Record<'a> {
    /// A declaration parsed from a frame or pack member.
    Declaration {
        /// Kind of record or unrecognized value.
        kind: FrameType,
        /// Declared or verified digest and length.
        name: ValueName,
        /// Media type, when supplied.
        media_type: Option<&'a str>,
        /// Validated recipe entries, when applicable.
        entries: Option<RecipeEntries<'a>>,
    },
    /// Verified bytes of a stored unit.
    Unit {
        /// Declared or verified digest and length.
        name: ValueName,
        /// Verified decoded bytes of the unit.
        bytes: &'a [u8],
    },
    /// A unit differs from its declared digest.
    UnitMismatch(ValueName),
}

/// A failure during bounded replay of a validated recipe.
#[derive(Debug)]
#[non_exhaustive]
pub enum RecipeReplayError {
    /// The recipe could not be read or the completed blob digest disagreed.
    Verification(ReadFailure),
    /// A unit exceeds the supplied scratch buffer.
    Scratch(ValueName),
    /// The unit store could not supply the requested bytes.
    Load(io::Error),
    /// No earlier unit or unit in the current pack supplies this name.
    Missing(ValueName),
    /// The loaded bytes disagree with the requested unit name.
    UnitDigest(ValueName),
    /// The output writer refused the decoded bytes.
    Write(io::Error),
}

impl fmt::Display for RecipeReplayError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Verification(cause) => cause.fmt(out),
            Self::Scratch(unit) => {
                write!(out, "GTS recipe unit needs {} scratch bytes", unit.length)
            }
            Self::Load(cause) => write!(out, "GTS recipe unit load failed: {cause}"),
            Self::Missing(unit) => write!(out, "GTS recipe unit is absent: {unit:?}"),
            Self::UnitDigest(unit) => write!(out, "GTS recipe unit digest disagrees for {unit:?}"),
            Self::Write(cause) => write!(out, "GTS recipe output write failed: {cause}"),
        }
    }
}

impl std::error::Error for RecipeReplayError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Verification(cause) => Some(cause),
            Self::Load(cause) | Self::Write(cause) => Some(cause),
            Self::Scratch(_) | Self::Missing(_) | Self::UnitDigest(_) => None,
        }
    }
}

impl purrdf_hash::error::StructuredError for RecipeReplayError {
    purrdf_hash::error_visit! {
        Verification(cause) => "gts-v2-recipe-replay-verification" { "cause" => Cause(cause) },
        Scratch(unit) => "gts-v2-recipe-replay-scratch" { "unit" => Record(unit) },
        Load(cause) => "gts-v2-recipe-replay-load" { "cause" => Cause(cause) },
        Missing(unit) => "gts-v2-recipe-replay-missing" { "unit" => Record(unit) },
        UnitDigest(unit) => "gts-v2-recipe-replay-unit-digest" { "unit" => Record(unit) },
        Write(cause) => "gts-v2-recipe-replay-write" { "cause" => Cause(cause) },
    }
}

impl RecipeEntries<'_> {
    /// Recheck the declared units and write their bytes in recipe order.
    ///
    /// The loader fills the entire supplied slice from earlier verified
    /// arrivals in the same segment. The caller scopes that storage and
    /// returns `Ok(true)` for a filled buffer or `Ok(false)` for an absent
    /// unit. Replay can then use a verified unit in the current pack.
    /// Scratch space need only hold one unit. Each unit's bytes are
    /// checked before the write. The returned name confirms the digest of
    /// the complete recipe. To accept a committed archive, also check the
    /// stream's settled frame and file-end results before publishing output.
    ///
    /// # Errors
    /// Returns a capacity, source, output or digest failure. The output may
    /// already contain a prefix when an error occurs.
    pub fn replay(
        self,
        scratch: &mut [u8],
        mut load: impl FnMut(ValueName, &mut [u8]) -> io::Result<bool>,
        output: impl io::Write,
    ) -> Result<ValueName, RecipeReplayError> {
        self.replay_with_lengths(
            scratch,
            |unit, bytes| Ok(load(unit, bytes)?.then_some(unit.length)),
            output,
        )
    }

    /// The loader returns the indexed length and fills the buffer only on a match.
    pub(in crate::v2) fn replay_with_lengths(
        self,
        scratch: &mut [u8],
        mut load: impl FnMut(ValueName, &mut [u8]) -> io::Result<Option<u64>>,
        mut output: impl io::Write,
    ) -> Result<ValueName, RecipeReplayError> {
        let mut digest = Hasher::new_derive_key(UNIT_CONTEXT);
        for entry in self.iter() {
            let unit = entry.map_err(|cause| RecipeReplayError::Verification(cause.into()))?;
            let bytes = usize::try_from(unit.length)
                .ok()
                .and_then(|length| scratch.get_mut(..length))
                .ok_or(RecipeReplayError::Scratch(unit))?;
            let verified =
                if let Some(length) = load(unit, bytes).map_err(RecipeReplayError::Load)? {
                    if length != unit.length {
                        return Err(RecipeReplayError::Verification(ReadFailure::UnitLength(
                            unit,
                        )));
                    }
                    if ValueName::of(bytes) != unit {
                        return Err(RecipeReplayError::UnitDigest(unit));
                    }
                    &*bytes
                } else {
                    let packed = self.pack_units.and_then(|units| units.get(&unit.digest));
                    match packed {
                        Some(source) if source.len() == bytes.len() => *source,
                        Some(_) => {
                            return Err(RecipeReplayError::Verification(ReadFailure::UnitLength(
                                unit,
                            )));
                        }
                        None => return Err(RecipeReplayError::Missing(unit)),
                    }
                };
            digest.update(verified);
            output
                .write_all(verified)
                .map_err(RecipeReplayError::Write)?;
        }
        if digest.finalize().as_bytes() != &self.name.digest {
            return Err(RecipeReplayError::Verification(ReadFailure::BlobDigest));
        }
        Ok(self.name)
    }
}

pub(in crate::v2) fn inspect(
    kind: FrameType,
    mut content: Fields<'_>,
    bytes: &[u8],
    registry: NonZeroU64,
    mut deliver: impl FnMut(u64, Record<'_>) -> Result<(), ReadFailure>,
) -> Result<u64, ReadFailure> {
    let mut mismatches = 0;
    let mut deliver = |index, record| {
        mismatches += u64::from(matches!(record, Record::UnitMismatch(_)));
        deliver(index, record)
    };
    match kind {
        FrameType::Chunk | FrameType::Blob => {
            let unit = UnitDeclaration::read(&mut content, kind == FrameType::Blob)?;
            records(
                unit,
                bytes,
                ValueName::of(bytes).digest == unit.digest,
                |record| deliver(0, record),
            )?;
        }
        FrameType::Recipe | FrameType::Value => {
            let recipe = RecipeDeclaration::read(&mut content, kind == FrameType::Recipe)?;
            let entries = recipe.visit_entries(bytes, 0, |_, _| Ok(()))?;
            deliver(0, declaration(recipe, entries))?;
        }
        FrameType::External => {
            let ExternalBlob { name, media_type } = read_external(content, registry)?;
            deliver(
                0,
                Record::Declaration {
                    kind: FrameType::External,
                    name,
                    media_type,
                    entries: None,
                },
            )?;
        }
        FrameType::Pack => {
            content.record(2)?;
            let count = content.positive(MalformedReason::OutOfRange)?;
            let length_offset = content.offset();
            let unit_length = content.uint()?;
            let pack = Pack::read(bytes, count.get(), registry)?;
            if pack.unit_length != u128::from(unit_length) {
                return Err(
                    WireError::new(MalformedReason::InconsistentCounts, length_offset).into(),
                );
            }
            let mut members = pack.members_with(|recipe, bytes, offset| {
                recipe.visit_entries(bytes, offset, |_, _| Ok(()))
            })?;
            let mut units = FastMap::default();
            let has_recipes = members
                .iter()
                .any(|member| matches!(member, Member::Recipe(..)));
            for member in &mut members {
                if let Member::Unit(unit, bytes) = member {
                    if ValueName::of(bytes).digest != unit.digest {
                        *member = Member::DamagedUnit(*unit, bytes);
                    } else if has_recipes {
                        units.try_reserve(1)?;
                        units.entry(unit.digest).or_insert(*bytes);
                    }
                }
            }
            for (index, member) in members.into_iter().enumerate() {
                match member {
                    Member::Unit(unit, bytes) | Member::DamagedUnit(unit, bytes) => {
                        records(unit, bytes, matches!(member, Member::Unit(..)), |record| {
                            deliver(index as u64, record)
                        })?;
                    }
                    Member::Recipe(recipe, mut entries) => {
                        entries.pack_units = Some(&units);
                        deliver(index as u64, declaration(recipe, entries))?;
                    }
                }
            }
        }
        _ => return Err(ReadFailure::Frame(kind)),
    }
    Ok(mismatches)
}

fn records<'a>(
    unit: UnitDeclaration<'a>,
    bytes: &'a [u8],
    verified: bool,
    mut deliver: impl FnMut(Record<'a>) -> Result<(), ReadFailure>,
) -> Result<(), ReadFailure> {
    let name = ValueName {
        digest: unit.digest,
        length: bytes.len() as u64,
    };
    if let UnitKind::Blob(media_type) = unit.kind {
        deliver(Record::Declaration {
            kind: FrameType::Blob,
            name,
            media_type,
            entries: None,
        })?;
    }
    if verified {
        deliver(Record::Unit { name, bytes })
    } else {
        deliver(Record::UnitMismatch(name))
    }
}

fn declaration<'a>(recipe: RecipeDeclaration<'a>, entries: RecipeEntries<'a>) -> Record<'a> {
    let (kind, media_type) = match recipe.kind {
        RecipeKind::Blob(media_type) => (FrameType::Recipe, media_type),
        RecipeKind::Value => (FrameType::Value, None),
    };
    Record::Declaration {
        kind,
        name: recipe.name,
        media_type,
        entries: Some(entries),
    }
}

#[cfg(test)]
mod tests {
    use crate::FastMap;
    use crate::v2::forward::{Event, Stream, Value};
    use crate::v2::{FrameField, Item, ReadCapacity, SegmentWriter};

    use super::*;

    #[test]
    fn forward_delivers_blob_declaration_before_its_verified_unit() {
        let mut writer = SegmentWriter::new(Vec::new()).unwrap();
        let digest = writer.add_blob(b"unit", Some("text/plain")).unwrap();
        let bytes = writer.into_inner();
        let opener = Item::first(&bytes).unwrap().unwrap();
        let item = Item::first(&bytes[opener.bytes().len()..])
            .unwrap()
            .unwrap();
        let frame = item.frame().unwrap().unwrap();
        let name = ValueName { digest, length: 4 };

        let mut observed = 0;
        let content = frame.read_field(FrameField::Content);
        let payload = frame.read_field(FrameField::Payload).bytes().unwrap();
        inspect(
            FrameType::Blob,
            content,
            payload,
            NonZeroU64::MIN,
            |index, value| {
                assert_eq!(index, 0);
                let expected = match observed {
                    0 => Record::Declaration {
                        kind: FrameType::Blob,
                        name,
                        media_type: Some("text/plain"),
                        entries: None,
                    },
                    1 => Record::Unit {
                        name,
                        bytes: b"unit",
                    },
                    _ => panic!("unexpected blob arrival"),
                };
                assert_eq!(value, expected);
                observed += 1;
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(observed, 2);

        let mut mismatch = false;
        inspect(
            FrameType::Blob,
            content,
            b"mist",
            NonZeroU64::MIN,
            |index, value| {
                assert_eq!(index, 0);
                mismatch |= value == Record::UnitMismatch(name);
                Ok(())
            },
        )
        .unwrap();
        assert!(mismatch);
    }

    #[test]
    fn forward_recipe_can_replay_later_members_of_its_pack() {
        use crate::v2::{ReadGraph, read};

        let packed = include_bytes!(
            "../../../../tests/fixtures/v2/P4/rebuild-unit-after-recipe.pack-recipe-first.bin"
        );
        let ReadGraph::Second(graph) = read(packed, ReadCapacity::default()).unwrap() else {
            panic!("expected the generation 2 packed blob");
        };
        let [expected] = graph.blobs.as_slice() else {
            panic!("expected one verified blob");
        };
        let mut stream = Stream::new(ReadCapacity::default());
        let mut scratch = [0; 128];
        let mut output = Vec::new();
        let mut units = 0;
        let mut verified = None;
        stream
            .feed(packed, |event| match event {
                Event::Arrival(_, Value::Blob(Record::Unit { .. })) => units += 1,
                Event::Arrival(
                    _,
                    Value::Blob(Record::Declaration {
                        entries: Some(entries),
                        ..
                    }),
                ) => {
                    assert_eq!(units, 0);
                    let failed = entries.replay(
                        &mut scratch,
                        |_, _| Err(io::ErrorKind::NotFound.into()),
                        &mut output,
                    );
                    assert!(matches!(failed, Err(RecipeReplayError::Load(cause))
                        if cause.kind() == io::ErrorKind::NotFound));
                    assert_eq!(output, [] as [u8; 0]);
                    verified = Some(
                        entries
                            .replay(&mut scratch, |_, _| Ok(false), &mut output)
                            .unwrap(),
                    );
                }
                _ => {}
            })
            .unwrap();
        assert_eq!(units, 2);
        assert_eq!(verified, Some(expected.name));
        assert_eq!(output, expected.bytes.as_ref());
    }

    #[test]
    fn forward_recipe_replays_ordered_units_through_caller_scratch() {
        let source = (0..300 * 1024)
            .map(|index| (index / 257) as u8)
            .collect::<Vec<_>>();
        let mut writer = SegmentWriter::new(Vec::new()).unwrap();
        let expected = writer.add_chunked_blob(&source, None).unwrap();
        writer.add_commit().unwrap();

        let mut units = FastMap::default();
        let mut scratch = vec![0; 256 * 1024];
        let mut written = Vec::new();
        let mut verified = None;
        let mut stream = Stream::new(ReadCapacity::default());
        for bytes in writer.into_inner().chunks(8192) {
            stream
                .feed(bytes, |event| {
                    let Event::Arrival(_, Value::Blob(record)) = event else {
                        return;
                    };
                    match record {
                        Record::Unit { name, bytes } => {
                            units.entry(name.digest).or_insert_with(|| bytes.to_vec());
                        }
                        Record::Declaration {
                            entries: Some(entries),
                            ..
                        } => {
                            let load = |unit: ValueName, bytes: &mut [u8]| {
                                bytes.copy_from_slice(&units[&unit.digest]);
                                Ok(true)
                            };
                            verified =
                                Some(entries.replay(&mut scratch, load, &mut written).unwrap());

                            let mut loads = 0;
                            let mut prefix = Vec::new();
                            let altered = entries.replay(
                                &mut scratch,
                                |unit, bytes| {
                                    load(unit, bytes)?;
                                    loads += 1;
                                    if loads == 2 {
                                        bytes[0] ^= 1;
                                    }
                                    Ok(true)
                                },
                                &mut prefix,
                            );
                            assert!(matches!(altered, Err(RecipeReplayError::UnitDigest(_))));
                            assert!(!prefix.is_empty() && prefix.len() < source.len());
                            assert_eq!(prefix, source[..prefix.len()]);
                        }
                        _ => {}
                    }
                })
                .unwrap();
        }
        assert_eq!(verified, Some(expected));
        assert_eq!(written, source);
    }
}
