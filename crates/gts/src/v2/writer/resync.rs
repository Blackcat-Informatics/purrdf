// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Registry 3 resync opener assembly for a checked append.

use std::io::{self, Cursor, Write};
use std::num::NonZeroUsize;

use purrdf_hash::blake3::Hasher;
use purrdf_lex::cbor::head;
use thin_rust_error::StructuredError;

use crate::v2::fields::{write_option, write_uint};
use crate::v2::header::{HEADER_CONTEXT, ResyncMarker};
use crate::v2::read::file_findings::{TORN_TAIL, UNDELIMITABLE_INPUT};
use crate::v2::{BLAKE3_256, FramingDamage, Lineage, Profile, RESYNC_MAX_BYTES};

use super::Digest;

/// Precise terminal defects recorded by the checked append.
#[derive(Clone, Copy)]
pub(super) enum TailMarks {
    None,
    Torn { start: u64 },
    Filled { torn_start: u64, filler_start: u64 },
}

const OPENER_BUFFER: usize = 320;
const MARK_BUFFER: usize = 37;

#[derive(Clone, Copy, Default)]
pub(super) struct FramingObservations {
    undelimitable: Option<Observed>,
    torn: Option<Observed>,
}

#[derive(Clone, Copy)]
struct Observed {
    start: u64,
    end: u64,
    count: u64,
}

impl FramingObservations {
    pub(super) fn record(&mut self, damage: FramingDamage, read_end: usize) {
        let (group, start, len) = match damage {
            FramingDamage::Undelimitable { offset, length } => {
                (&mut self.undelimitable, offset, length)
            }
            FramingDamage::TornTail { offset, length } => (&mut self.torn, offset, length),
        };
        // Evidence is from the original read. No observed extent may
        // include bytes supplied by the appender itself.
        let Some(end) = start
            .checked_add(len)
            .filter(|&end| end <= read_end && len != 0)
        else {
            return;
        };
        let start = start as u64;
        let end = end as u64;
        if let Some(group) = group {
            group.start = group.start.min(start);
            group.end = group.end.max(end);
            group.count += 1;
        } else {
            *group = Some(Observed {
                start,
                end,
                count: 1,
            });
        }
    }
}

pub(super) struct ResyncOpener {
    // The fixed fields and identifier fit below 152 bytes. At most four
    // framing marks of at most 37 bytes each fit in the remainder.
    bytes: [u8; OPENER_BUFFER],
    len: usize,
    pub(super) identifier: Digest,
}

impl ResyncOpener {
    pub(super) fn bytes(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

pub(super) fn encode(
    placement: u64,
    profile: Option<Profile>,
    lineage: Option<Lineage<&Digest>>,
    past: Option<&Digest>,
    marks: TailMarks,
    observed: FramingObservations,
) -> io::Result<ResyncOpener> {
    let mut bytes = [0; OPENER_BUFFER];
    let mut output = Cursor::new(bytes.as_mut_slice());
    // Hash the 10-field form with no identifier, but write the 11-field
    // opener. All fields that follow the two array heads are identical.
    output.write_all(ResyncMarker::BYTES)?;
    write_uint(&mut output, crate::v2::REGISTRY_VERSION)?;
    write_uint(&mut output, BLAKE3_256)?;
    write_option(&mut output, profile, |out, profile| {
        write_uint(out, u64::from(profile as u8))
    })?;
    write_option(&mut output, lineage, |out, link| {
        head::write_head(out, head::ARRAY, 2)?;
        head::write_bytes(out, link.previous_head)?;
        write_uint(out, link.ordinal.get())
    })?;
    write_uint(&mut output, placement)?;
    write_option(&mut output, past, |out, digest| {
        head::write_bytes(out, digest)
    })?;
    write_marks(&mut output, marks, observed, placement)?;
    let mut hasher = Hasher::new_derive_key(HEADER_CONTEXT);
    hasher.update(&[0x8a]);
    hasher.update(&output.get_ref()[1..output.position() as usize]);
    let identifier = *hasher.finalize().as_bytes();
    head::write_bytes(&mut output, &identifier)?;
    let len = output.position() as usize;
    Ok(ResyncOpener {
        bytes,
        len,
        identifier,
    })
}

pub(super) struct OpeningAppend<'a> {
    pub(super) read_end: u64,
    pub(super) filler: usize,
    pub(super) profile: Option<Profile>,
    pub(super) lineage: Option<Lineage<&'a Digest>>,
    pub(super) past: Option<&'a Digest>,
    pub(super) marks: TailMarks,
    pub(super) observed: FramingObservations,
}

impl OpeningAppend<'_> {
    /// Append the filler and opener together. The callback returns the
    /// position just after its own append, not the current end of file.
    pub(super) fn append(
        self,
        corrections: NonZeroUsize,
        mut append_once: impl FnMut(&[u8]) -> io::Result<u64>,
    ) -> io::Result<(Digest, u64)> {
        let mut bytes = [0; RESYNC_MAX_BYTES + OPENER_BUFFER];
        self.place(corrections, |filler, opener| {
            let length = filler + opener.bytes().len();
            bytes[filler..length].copy_from_slice(opener.bytes());
            Ok(AppendReceipt {
                end: append_once(&bytes[..length])?,
                length,
                value: opener.identifier,
            })
        })
    }

    pub(super) fn place<T, E>(
        self,
        corrections: NonZeroUsize,
        mut publish: impl FnMut(usize, &ResyncOpener) -> Result<AppendReceipt<T>, E>,
    ) -> Result<(T, u64), E>
    where
        E: From<io::Error> + std::error::Error + Send + Sync + 'static,
    {
        let Self {
            read_end,
            filler,
            profile,
            lineage,
            past,
            marks,
            observed,
        } = self;
        let placement = read_end
            .checked_add(filler as u64)
            .filter(|_| filler <= RESYNC_MAX_BYTES)
            .ok_or_else(invalid_position)?;
        let original = encode(placement, profile, lineage, past, marks, observed)?;
        let receipt = publish(filler, &original)?;
        if append_start(receipt.end, receipt.length, read_end)? == read_end {
            return Ok((receipt.value, receipt.end));
        }
        // Once the prefix has moved we have no evidence for its actual
        // lineage, bytes or marks. Keep the displaced bytes and correct
        // only the new opener's placement. Never write a second filler.
        let mut end = receipt.end;
        for _ in 0..corrections.get() {
            let fresh = encode(
                end,
                profile,
                None,
                None,
                TailMarks::None,
                FramingObservations::default(),
            )
            .map_err(|error| displaced(end, E::from(error)))?;
            let receipt = publish(0, &fresh).map_err(|error| displaced(end, error))?;
            let start = append_start(receipt.end, receipt.length, end)
                .map_err(|error| displaced(end, E::from(error)))?;
            if start == end {
                return Ok((receipt.value, receipt.end));
            }
            end = receipt.end;
        }
        let kind = io::ErrorKind::WouldBlock;
        Err(E::from(io::Error::new(
            kind,
            DisplacedAppend {
                confirmed_end: end,
                cause: E::from(io::Error::from(kind)),
            },
        )))
    }
}

/// Failure after the sink confirmed an append at an unexpected position.
///
/// This is the inner cause of the returned I/O error. `E` is `io::Error`
/// for opener-only appends and [`super::SegmentWriteError`] for staged appends.
#[derive(Debug)]
pub struct DisplacedAppend<E> {
    /// End of the last confirmed displaced write. The file may be longer.
    pub confirmed_end: u64,
    /// The original correction failure, or `WouldBlock` when the budget is spent.
    pub cause: E,
}

impl<E: std::fmt::Display> std::fmt::Display for DisplacedAppend<E> {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            out,
            "resync append displaced through byte {}: {}",
            self.confirmed_end, self.cause
        )
    }
}

impl<E: std::error::Error + 'static> std::error::Error for DisplacedAppend<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.cause)
    }
}

impl<E: StructuredError> StructuredError for DisplacedAppend<E> {
    thin_rust_error::error_visit! {
        @record self { confirmed_end, cause } => "gts-v2-append-displaced" {
            "confirmed_end" => ByteCount(u128::from(self.confirmed_end)),
            "cause" => Cause(&self.cause),
        }
    }
}

fn displaced<E>(confirmed_end: u64, cause: E) -> E
where
    E: From<io::Error> + std::error::Error + Send + Sync + 'static,
{
    E::from(io::Error::other(DisplacedAppend {
        confirmed_end,
        cause,
    }))
}

pub(super) struct AppendReceipt<T> {
    pub(super) end: u64,
    pub(super) length: usize,
    pub(super) value: T,
}

fn append_start(end: u64, length: usize, earliest: u64) -> io::Result<u64> {
    end.checked_sub(length as u64)
        .filter(|&actual| actual >= earliest)
        .ok_or_else(invalid_position)
}

fn invalid_position() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid resync append position")
}

fn target(output: &mut impl Write, start: u64, end: u64) -> io::Result<()> {
    let len = end
        .checked_sub(start)
        .filter(|&len| len != 0)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid resync mark extent"))?;
    output.write_all(&[0x83, 2])?;
    write_uint(output, start)?;
    write_uint(output, len)
}

fn defect(output: &mut impl Write, code: u64, finding: Observed) -> io::Result<()> {
    output.write_all(&[0x85, 2])?;
    target(output, finding.start, finding.end)?;
    write_uint(output, code)?;
    output.write_all(&[0x81, 1])?;
    write_uint(output, finding.count)
}

#[derive(Clone, Copy)]
struct EncodedMark {
    bytes: [u8; MARK_BUFFER],
    len: usize,
}

impl EncodedMark {
    fn new(write: impl FnOnce(&mut Cursor<&mut [u8]>) -> io::Result<()>) -> io::Result<Self> {
        let mut bytes = [0; MARK_BUFFER];
        let mut cursor = Cursor::new(bytes.as_mut_slice());
        write(&mut cursor)?;
        let len = cursor.position() as usize;
        Ok(Self { bytes, len })
    }

    fn bytes(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

fn write_marks(
    output: &mut impl Write,
    marks: TailMarks,
    mut observed: FramingObservations,
    placement: u64,
) -> io::Result<()> {
    let mut encoded = [None; 4];
    match marks {
        TailMarks::None => {}
        TailMarks::Torn { start } => {
            // With no filler this is an ordinary torn finding and shares
            // its group with earlier torn regions, if any.
            if let Some(group) = &mut observed.torn {
                group.start = group.start.min(start);
                group.end = placement;
                group.count += 1;
            } else {
                observed.torn = Some(Observed {
                    start,
                    end: placement,
                    count: 1,
                });
            }
        }
        TailMarks::Filled {
            torn_start,
            filler_start,
        } => {
            if !placement
                .checked_sub(filler_start)
                .is_some_and(|length| (1..=RESYNC_MAX_BYTES as u64).contains(&length))
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid resync filler extent",
                ));
            }
            encoded[0] = Some(EncodedMark::new(|out| {
                out.write_all(&[0x82, 3])?;
                target(out, filler_start, placement)
            })?);
            encoded[1] = Some(EncodedMark::new(|out| {
                defect(
                    out,
                    TORN_TAIL,
                    Observed {
                        start: torn_start,
                        end: filler_start,
                        count: 1,
                    },
                )
            })?);
        }
    }
    for (slot, code, finding) in [
        (2, UNDELIMITABLE_INPUT, observed.undelimitable),
        (3, TORN_TAIL, observed.torn),
    ] {
        if let Some(finding) = finding {
            encoded[slot] = Some(EncodedMark::new(|out| defect(out, code, finding))?);
        }
    }
    encoded.sort_unstable_by(|a, b| {
        a.as_ref()
            .map(EncodedMark::bytes)
            .cmp(&b.as_ref().map(EncodedMark::bytes))
    });
    head::write_head(output, head::ARRAY, encoded.iter().flatten().count() as u64)?;
    for mark in encoded.iter().flatten() {
        output.write_all(mark.bytes())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::{FramingObservations, OpeningAppend, TailMarks};
    use crate::v2::{
        AppendOutcome, CheckedAppend, Item, PayloadBudget, ReadLimits, ResyncScan, SegmentWriter,
        SignatureInputs, append_checked,
    };
    use std::num::NonZeroUsize;

    #[test]
    fn checked_append_groups_two_recovered_framing_breaks_over_their_smallest_range() {
        let mut file = SegmentWriter::new(Vec::new()).unwrap().into_inner();
        assert_eq!(file.len(), 11);
        for offset in [11, 76] {
            assert_eq!(file.len(), offset);
            file.push(0x1c); // A reserved CBOR head, followed by a placed recovery opener.
            let length = file.len() as u64;
            file = SegmentWriter::append_resync(file, length, NonZeroUsize::MIN, |file, bytes| {
                file.write_all(bytes)?;
                Ok(file.len() as u64)
            })
            .unwrap()
            .into_inner();
        }
        let end = file.len();
        let CheckedAppend::Opened { outcome, writer } = append_checked(
            file.clone(),
            file,
            None,
            ReadLimits::default(),
            &SignatureInputs::default(),
            None,
            NonZeroUsize::MIN,
            |file, bytes| {
                file.write_all(bytes)?;
                Ok(file.len() as u64)
            },
        )
        .unwrap() else {
            panic!("the damaged generation 2 file can be appended to");
        };
        assert_eq!(outcome, AppendOutcome::AppendedResync);
        let file = writer.into_inner();
        let opener = Item::first(&file[end..]).unwrap().unwrap();
        let (_, marks) = opener.array_element(9).unwrap().unwrap();
        // One undelimitable-input group over [11, 77), no reason filter,
        // and the actual count rather than the length of the covered range.
        assert_eq!(
            marks,
            &[0x81, 0x85, 2, 0x83, 2, 11, 0x18, 66, 8, 0x81, 1, 2]
        );
    }

    #[test]
    fn a_torn_first_header_gets_a_placed_opener_without_filler() {
        let mut file = SegmentWriter::new(Vec::new()).unwrap().into_inner();
        file.truncate(10);
        let past = purrdf_hash::blake3::derive_key("gts2 unit", &file);
        let (head, _) = OpeningAppend {
            read_end: 10,
            filler: 0,
            profile: None,
            lineage: None,
            past: Some(&past),
            marks: TailMarks::Torn { start: 0 },
            observed: FramingObservations::default(),
        }
        .append(NonZeroUsize::MIN, |bytes| {
            assert_eq!(bytes[0], 0x8b);
            file.extend_from_slice(bytes);
            Ok(file.len() as u64)
        })
        .unwrap();
        let mut budget = PayloadBudget::new(ReadLimits::default().second_generation.payload);
        let result = ResyncScan::new(&file)
            .scan(10..11, &mut budget)
            .unwrap()
            .unwrap();
        assert_eq!(result.header.identifier(), Some(head));
        assert_eq!(result.bytes.len(), 108);
    }

    #[test]
    fn relocated_filler_is_written_once_and_the_final_opener_claims_its_actual_place() {
        for races in [0, 2] {
            let mut file = SegmentWriter::new(Vec::new()).unwrap().into_inner();
            let torn_start = file.len();
            file.extend_from_slice(&[0x42, b'a']);
            let read_end = file.len();
            let mut writes = 0;
            let mut final_place = 0;
            let (head, _) = OpeningAppend {
                read_end: read_end as u64,
                filler: 1,
                profile: None,
                lineage: None,
                past: None,
                marks: TailMarks::Filled {
                    torn_start: torn_start as u64,
                    filler_start: read_end as u64,
                },
                observed: FramingObservations::default(),
            }
            .append(NonZeroUsize::new(2).unwrap(), |bytes| {
                if writes < races {
                    file.extend_from_slice(&[0; 5]);
                }
                if writes == 0 {
                    assert_eq!(&bytes[..2], &[0, 0x8b]);
                } else {
                    assert_eq!(bytes[0], 0x8b);
                }
                final_place = file.len() + usize::from(writes == 0);
                file.extend_from_slice(bytes);
                writes += 1;
                Ok(file.len() as u64)
            })
            .unwrap();
            assert_eq!(writes, races + 1);
            let mut budget = PayloadBudget::new(ReadLimits::default().second_generation.payload);
            let accepted = ResyncScan::new(&file)
                .scan(read_end..file.len(), &mut budget)
                .unwrap()
                .unwrap();
            assert_eq!(accepted.offset, final_place);
            assert_eq!(accepted.header.identifier(), Some(head));
        }
    }
}
