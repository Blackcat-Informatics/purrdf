// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P12 state-operation observations from independent releases, requests
//! and storage faults. Only the authenticated operation description selects
//! the inputs. No comparison result is used to build a release or an edit.

mod assertions;
mod guests;
mod prefix;
mod private;
mod reads;

use super::{
    Bank, Change, EpochKey, Error, Failure, File, Ledger, Mode, Protection, ReadLimits, Release,
    Request, Resource, ValueName, edit, epoch, meter, page,
};
use crate::v2::state::{self, Action, Export};
use purrdf_hash::hex;
use purrdf_lex::json::Value as Json;

fn snapshot(
    release: &Release<'_>,
    file: &mut File,
    key: Option<&mut EpochKey<'_>>,
) -> state::Frozen {
    let export = Export {
        actor: [0x42; 32],
        audience: [0x43; 32],
        expected: file.head,
    };
    release.freeze(file, &export, key, &mut meter()).unwrap()
}

fn refusal(error: Error) -> Json {
    use purrdf_model::layout::LayoutError;
    Json::from(match error {
        Error::Layout(LayoutError::Overlap { .. }) | Error::Invalid => "invalid",
        Error::Layout(LayoutError::Overflow { .. }) | Error::Overflow => "overflow",
        Error::Mismatch => "mismatch",
        Error::Stale => "stale",
        Error::Conflict => "conflict",
        Error::Denied => "denied",
        Error::Incomplete => "incomplete",
        Error::Opaque => "opaque",
        Error::KeyCapacity | Error::Capacity { .. } => "capacity",
        Error::ShortRead(ref cause) if cause.kind() == std::io::ErrorKind::NotFound => "incomplete",
        Error::Storage(_) | Error::ShortRead(_) => "unavailable",
        other => panic!("unmapped state refusal {other:?}"),
    })
}

fn presence(image: &[u8]) -> Json {
    Json::from(if image[128] & 128 == 0 {
        "absent"
    } else {
        "present"
    })
}
fn exposure(image: &[u8], element: usize) -> Json {
    let offset = element * 4 + 2;
    Json::from(u64::from(u16::from_le_bytes([
        image[offset],
        image[offset + 1],
    ])))
}

fn initial(image: &[u8]) -> Json {
    let nonzero = image
        .iter()
        .enumerate()
        .filter(|(_, b)| **b != 0)
        .map(|(index, &value)| {
            Json::array([Json::from(index as u64), Json::from(u64::from(value))])
        });
    Json::object([
        ("length", Json::from(image.len() as u64)),
        ("nonzero_bytes", Json::array(nonzero)),
        ("temperature_7", presence(image)),
        ("exposure_7", exposure(image, 7)),
    ])
}

pub(in crate::v2) fn observe_state_operation(case: &Json, read: impl Fn(&str) -> Vec<u8>) -> Json {
    let label = case["label"].as_str().unwrap();
    let input = case["input"].as_str().unwrap();
    match input {
        "operation" => return guests::observe(label, read),
        "observation" => return assertions::observe(label, read),
        "crate" | "status" | "private-crate" | "two-page" => {}
        _ => panic!("unknown P12 input {input}"),
    }
    let private = input == "private-crate";
    let (prefix, pins) = prefix::prefix(label, private);
    let mut limits = meter().limits();
    if label == "page-limit" {
        limits[Resource::Pages] = 1;
    }
    let release = match Release::admit(
        &prefix,
        pins,
        ReadLimits::default(),
        &mut state::Meter::new(limits),
    ) {
        Ok(admitted) => admitted,
        Err(error) if matches!(label, "alias" | "overflow" | "page-limit") => {
            return refusal(error);
        }
        Err(error) => panic!("{label} failed admission {error:?}"),
    };
    let mut ledger = Ledger::default();
    let mut salt = 0;
    let mut entropy = || {
        salt += 1;
        Ok([salt; 32])
    };
    macro_rules! protect {
        ($key:expr) => {
            if private {
                Protection::Private {
                    key: &mut $key,
                    entropy: &mut entropy,
                }
            } else {
                Protection::Clear
            }
        };
    }
    let candidate = {
        let mut key = epoch(&mut ledger);
        release.initialize(protect!(key), &mut meter()).unwrap()
    };
    let original = candidate.bytes();
    let base = candidate
        .verify_installation(
            &release,
            original,
            private.then_some(&mut epoch(&mut ledger)),
            &mut meter(),
        )
        .unwrap();
    let extents = &base.extents;
    let mut file = File::new(original, &base.head());
    file.fence = Some(1);
    file.status = input == "status";
    match label {
        "initial" => return initial(snapshot(&release, &mut file, None).objects()[0].1),
        "missing" => return refusal(page::withheld_page(&release, original)),
        "duplicate" => {
            let first = extents.get(Bank::Zero, 0).unwrap();
            let second = extents.get(Bank::Zero, 1).unwrap();
            file.data.splice(
                second.start..second.end,
                original[first.start..first.end].iter().copied(),
            );
            return refusal(release.recover(&file.data, None, &mut meter()).unwrap_err());
        }
        "whole-page" | "forward-page" | "range-page" | "slot-length" | "page-revision"
        | "page-flags" => {
            return reads::read(label, &mut file.data, extents, &pins.definition.digest);
        }
        "certified" => file.protected = file.data.len() as u64,
        "decision-read" => file.unreadable = Some(extents.get(Bank::Zero, 2).unwrap().payload),
        "interrupt-data" => {
            // The host persists only the first inactive page and loses its acknowledgement.
            file.flush_after = Some(extents.get(Bank::One, 0).unwrap().identifier + 32);
            file.fail_flush = Some(2);
        }
        "interrupt-decision" => {
            file.stop_after = Some(extents.get(Bank::One, 2).unwrap().payload + 137);
        }
        "private-retry" => file.fail_flush = Some(2),
        "durable" => file.fail_flush = Some(3),
        _ => {}
    }
    let update = Change {
        field: 2,
        index: 7,
        value: Some(&[46, 0]),
    };
    let zero = Change {
        field: 1,
        index: 7,
        value: Some(&[0, 0]),
    };
    let mut changes = vec![match label {
        "present-zero" => zero,
        "packed" | "enum" => Change {
            field: 1,
            index: 257,
            value: Some(if label == "packed" { &[1] } else { &[2] }),
        },
        "unknown-field" => Change {
            field: 17,
            value: Some(&[0, 0]),
            ..update
        },
        _ => update,
    }];
    if input == "two-page" {
        changes.push(Change {
            field: 2,
            index: 16,
            value: Some(&[17, 0]),
        });
    }
    let mut request = edit(pins, &changes);
    if label == "epoch" {
        request.definition = pins.previous.unwrap().definition;
    }
    macro_rules! submit {
        ($request:expr) => {{
            let mut key = epoch(&mut ledger);
            release.transact(
                &mut file,
                $request,
                Mode::Submit,
                protect!(key),
                &mut meter(),
            )
        }};
    }
    match submit!(&request) {
        Ok(publication) => file.head = publication.head,
        Err(Failure::Refused(error)) => {
            assert_eq!(file.data, original);
            return refusal(error);
        }
        Err(Failure::Indeterminate(Error::Storage(_)))
            if matches!(
                label,
                "interrupt-data" | "interrupt-decision" | "private-retry" | "durable"
            ) => {}
        Err(failure) => panic!("{label} unexpected outcome {failure:?}"),
    }
    let terminal = usize::try_from(candidate.positions().last().unwrap().offset).unwrap();
    let unchanged = |data: &[u8]| {
        assert_eq!(data.len(), original.len());
        assert_eq!(&data[..prefix.len()], prefix);
        assert_eq!(&data[terminal..], &original[terminal..]);
    };
    unchanged(&file.data);
    let next_changes = [zero];
    let mut next = Request {
        invocation: [0x46; 32],
        action: Action::Changes(&next_changes),
        ..request
    };
    if matches!(label, "writers" | "retry" | "reused-id") {
        if label != "writers" {
            next.invocation = request.invocation;
        }
        if label == "retry" {
            next.action = Action::Changes(&changes);
        }
        let bytes = file.bytes;
        let outcome = submit!(&next);
        assert_eq!(file.bytes, bytes);
        return match outcome {
            Err(Failure::Refused(error)) if label == "writers" => {
                Json::array([Json::from("committed"), refusal(error)])
            }
            Err(Failure::Refused(error)) => refusal(error),
            Ok(publication) if publication.recovered => {
                Json::object([("generation", Json::from(publication.head.generation))])
            }
            other => panic!("{label} unexpected retry {other:?}"),
        };
    }
    let slot = |data: &[u8], coordinate| {
        extents
            .get(Bank::One, coordinate)
            .unwrap()
            .verify(data, &extents.opener, &mut meter())
            .unwrap()
            .unwrap()
            .stored
            .to_vec()
    };
    if label == "interrupt-data" {
        assert_eq!(file.flushes, 2);
        let persisted = slot(&file.data, 0);
        assert_eq!(&persisted[..8], &1_u64.to_le_bytes());
        assert_eq!(&persisted[8 + 30..8 + 32], &[46, 0]);
        let after = extents.get(Bank::One, 1).unwrap().start;
        assert_eq!(&file.data[after..], &original[after..]);
    }
    let interrupted = match label {
        "private-retry" => {
            let partial = slot(&file.data, 0);
            next.action = Action::Changes(&changes);
            file.fail_flush = None;
            file.head = submit!(&next).unwrap().head;
            Some(partial)
        }
        "secret-budget" | "private-present-zero" => {
            next.expected = file.head.generation;
            if label == "secret-budget" {
                ledger.encryptions = state::ENCRYPTIONS;
                let old = file.data.clone();
                let Err(Failure::Refused(error)) = submit!(&next) else {
                    panic!("expected refusal")
                };
                assert_eq!(file.data, old);
                return refusal(error);
            }
            file.head = submit!(&next).unwrap().head;
            None
        }
        "private-padding" | "private-tag" => {
            private::damage(
                &mut file.data,
                extents,
                &mut ledger,
                label == "private-padding",
            );
            return refusal(
                release
                    .recover(&file.data, Some(&mut epoch(&mut ledger)), &mut meter())
                    .unwrap_err(),
            );
        }
        "damaged-winner" | "no-key" => {
            if label == "damaged-winner" {
                file.data[extents.get(Bank::One, 1).unwrap().payload] ^= 1;
            }
            return refusal(release.recover(&file.data, None, &mut meter()).unwrap_err());
        }
        _ => None,
    };
    let recovered = release
        .recover(
            &file.data,
            private.then_some(&mut epoch(&mut ledger)),
            &mut meter(),
        )
        .unwrap();
    if label == "interrupt-data" {
        assert_eq!(recovered.head(), base.head());
    }
    file.head = recovered.head();
    let frozen = snapshot(
        &release,
        &mut file,
        private.then_some(&mut epoch(&mut ledger)),
    );
    let image = frozen.objects()[0].1;
    assert_eq!(ValueName::of(image).digest, file.head.image);
    unchanged(&file.data);
    let same = || Json::from("unchanged");
    let generation = Json::from(file.head.generation);
    match label {
        "update" => Json::object([
            ("bytes_30_31", Json::from(hex::encode(&image[30..32]))),
            ("generation", generation),
            ("following_commit", same()),
            ("immutable_index", same()),
            ("parity_stream", same()),
        ]),
        "present-zero" => Json::object([
            ("bytes_28_31", Json::from(hex::encode(&image[28..32]))),
            ("byte_128", Json::from(u64::from(image[128]))),
            ("temperature_7", presence(image)),
        ]),
        "packed" => {
            let offset = 257 * 2 / 8;
            let mask = 3_u8 << ((257 * 2) % 8);
            assert!(
                image
                    .iter()
                    .enumerate()
                    .all(|(i, b)| i == offset || *b == 0)
            );
            assert_eq!(image[offset] & !mask, 0xf3 & !mask);
            Json::object([
                ("offset", Json::from(offset as u64)),
                ("mask", Json::from(format!("{mask:02x}"))),
                ("before", Json::from("f3")),
                ("after", Json::from(format!("{:02x}", image[offset]))),
                ("other_bytes", same()),
            ])
        }
        "interrupt-data" | "interrupt-decision" | "durable" => Json::object([
            ("generation", generation),
            (
                "exposures",
                Json::array([exposure(image, 7), exposure(image, 16)]),
            ),
        ]),
        "private" | "private-retry" | "private-present-zero" => {
            let page = slot(&file.data, 0);
            let decision = slot(&file.data, 2);
            assert_ne!(page[..32], slot(original, 0)[..32]);
            assert_ne!(decision[..32], slot(original, 2)[..32]);
            let lengths = Json::array([
                Json::from(page.len() as u64),
                Json::from(slot(&file.data, 1).len() as u64),
            ]);
            if let Some(earlier) = interrupted {
                assert_ne!(page[..32], earlier[..32]);
                assert_ne!(page[32..288], earlier[32..288]);
                return Json::object([
                    ("generation", generation),
                    ("salt", Json::from("fresh")),
                    ("nonce_derivation", Json::from("new")),
                ]);
            }
            if label == "private-present-zero" {
                return Json::object([
                    ("generation", generation),
                    ("byte_128", Json::from(u64::from(image[128]))),
                    ("data_slot_lengths", lengths),
                    ("file_length", same()),
                ]);
            }
            Json::object([
                ("data_slot_lengths", lengths),
                ("decision_slot_length", Json::from(decision.len() as u64)),
                ("generation", generation),
                ("exposure_7", exposure(image, 7)),
                ("file_length", same()),
                ("salt", Json::from("fresh")),
            ])
        }
        _ => panic!("unexpected publication {label}"),
    }
}
