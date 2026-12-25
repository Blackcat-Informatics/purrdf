// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Registry 3 releases carrying the two-page P12 crate layout.

pub(super) mod executable;
mod handoff;
#[cfg(target_os = "linux")]
mod host;
mod observation;
pub(super) mod operations;
pub(super) mod page;
mod receipt;
mod session;

use super::{
    Access, Admission, Bank, Change, Charges, EpochKey, Error, Failure, FilePin, Head, Meter, Mode,
    Protection, Release, Request, Reservations, Resource, Storage, ValueName,
};
use crate::v2::{
    Binding, RdfFold, ReadLimits, ReferenceFold, Referent, ResolvedLeaf, SegmentWriter, Term,
};
use purrdf_hash::SecretArray;
use purrdf_lex::cbor::{
    Value::{self, Array, Bytes, Text},
    encode,
};
use std::io;

fn meter() -> Meter {
    Meter::new(Charges {
        values: [1 << 25; 10],
    })
}

fn fixture(private: bool) -> (Vec<u8>, Admission) {
    let (writer, admission) = release_writer(private);
    (writer.into_inner(), admission)
}

pub(in crate::v2) fn working_pair() -> (Vec<u8>, Vec<u8>) {
    let (prefix, admission) = fixture(false);
    let release = Release::admit(&prefix, admission, ReadLimits::default(), &mut meter()).unwrap();
    let candidate = release.initialize(Protection::Clear, &mut meter()).unwrap();
    let working = candidate
        .bytes()
        .strip_prefix(prefix.as_slice())
        .unwrap()
        .to_vec();
    drop(release);
    (prefix, working)
}

fn release_writer(private: bool) -> (SegmentWriter<Vec<u8>>, Admission) {
    operation_writer(private, None)
}

#[derive(Clone, Copy, Default)]
enum Parameters {
    #[default]
    FullWidth,
    Minutes,
    Status,
    Unsigned,
    Neighbour,
}

#[derive(Clone, Copy, Default)]
enum Descriptor {
    #[default]
    Valid,
    StaleSchema,
    WrongAbi,
    UnknownImport,
}

#[derive(Clone, Copy, Default)]
struct Program<'a> {
    parameters: Parameters,
    runtime: &'a str,
    code: &'a [u8],
    indexed: bool,
    missing: bool,
    descriptor: Descriptor,
    suppress_duplicate: Option<bool>,
}

fn n(i: u64) -> Value {
    Value::from(i)
}
fn absent() -> Value {
    Array(vec![n(1)])
}
fn text(s: &str) -> Value {
    Text(s.into())
}
fn bound(i: i64) -> Value {
    Array(vec![n(2), Bytes(i.to_le_bytes().to_vec())])
}
fn pin(bytes: &[u8]) -> Value {
    let name = ValueName::of(bytes);
    Array(vec![
        Array(vec![n(1), Bytes(name.digest.to_vec())]),
        n(name.length),
    ])
}

fn crate_schema() -> Vec<u8> {
    encode(&Array(vec![
        Array(vec![
            n(1),
            text("temperature"),
            text("tenths Celsius"),
            text("int"),
            n(32),
            bound(-32768),
            bound(32767),
            absent(),
        ]),
        Array(vec![
            n(2),
            text("exposure"),
            text("minutes"),
            text("uint"),
            n(32),
            bound(0),
            bound(65535),
            absent(),
        ]),
    ]))
}

fn crate_layout(offset: u64, stride: u64) -> Vec<u8> {
    encode(&Array(vec![
        Array(vec![n(1), n(0), n(16), n(32), Array(vec![n(2), n(1024)])]),
        Array(vec![n(2), n(offset), n(16), n(stride), absent()]),
    ]))
}

fn add_asset(
    writer: &mut SegmentWriter<Vec<u8>>,
    rdf: &mut RdfFold,
    links: &mut ReferenceFold,
    name: &str,
    body: &[u8],
) {
    let iri = format!("https://example.org/{name}");
    let term = rdf.intern_term(Term::Iri(iri.into())).unwrap();
    let digest = writer.add_blob(body, None).unwrap();
    links.bindings.push(Binding {
        term: ResolvedLeaf::Named(term),
        referent: Referent::Blob(digest),
    });
}

fn status_assets() -> (Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>) {
    let dictionary = encode(&Array(
        [0, 1, 3]
            .map(|v| Array(vec![n(v), text(&format!("status{v}"))]))
            .to_vec(),
    ));
    let schema = encode(&Array(vec![Array(vec![
        n(1),
        text("status"),
        text("one"),
        text("enum"),
        n(1024),
        bound(0),
        bound(3),
        Array(vec![n(2), pin(&dictionary)]),
    ])]));
    let layout = encode(&Array(vec![Array(vec![n(1), n(0), n(2), n(2), absent()])]));
    let mut initial = vec![0; 256];
    initial[64] = 0xf3;
    (schema, layout, initial, dictionary)
}

fn assets(status: bool) -> (Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>) {
    if status {
        return status_assets();
    }
    let mut initial = vec![0; 132];
    initial[30] = 44;
    (crate_schema(), crate_layout(16, 32), initial, vec![])
}

fn operation_writer(
    private: bool,
    program: Option<Program<'_>>,
) -> (SegmentWriter<Vec<u8>>, Admission) {
    let status = program.is_some_and(|p| matches!(p.parameters, Parameters::Status));
    let (schema, layout, mut initial, dictionary) = assets(status);
    if matches!(
        program,
        Some(Program {
            parameters: Parameters::FullWidth,
            ..
        })
    ) {
        // Adjacent presence bits bracket the guest's single writable bit.
        initial[128] = 0b101;
    }
    let protection = if private {
        Array(vec![
            text("private"),
            Array(vec![n(2), Bytes(vec![0x20; 32])]),
        ])
    } else {
        Array(vec![text("clear"), absent()])
    };
    let definition = encode(&Array(vec![
        text("gts2 state"),
        n(1),
        Bytes(vec![if private { 0x12 } else { 0x11 }; 32]),
        n(0),
        pin(&schema),
        pin(&layout),
        pin(&initial),
        Array(if status {
            vec![n(256)]
        } else {
            vec![n(64), n(68)]
        }),
        protection,
        absent(),
    ]));
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    let mut rdf = RdfFold::default();
    let mut links = ReferenceFold::default();
    for (name, body) in [
        ("schema", &schema),
        ("layout", &layout),
        ("image", &initial),
        ("definition", &definition),
    ] {
        add_asset(&mut writer, &mut rdf, &mut links, name, body);
    }
    if status {
        add_asset(&mut writer, &mut rdf, &mut links, "dictionary", &dictionary);
    }
    if let Some(Program {
        parameters,
        runtime,
        code,
        indexed,
        missing,
        descriptor,
        suppress_duplicate,
    }) = program
    {
        let iri = "https://example.org/execute";
        let program = "https://example.org/program";
        let minutes = !matches!(parameters, Parameters::FullWidth);
        let width = if matches!(parameters, Parameters::Unsigned) || !minutes {
            8
        } else {
            2
        };
        let range = || {
            if matches!(parameters, Parameters::Status) {
                return Array(vec![Array(vec![n(1), n(257), n(2)])]);
            }
            if matches!(parameters, Parameters::Neighbour) {
                return Array(vec![Array(vec![n(2), n(7), n(2)])]);
            }
            if minutes {
                return Array(vec![Array(vec![n(2), n(7), n(1)])]);
            }
            Array(vec![
                Array(vec![n(1), n(0), n(3)]),
                Array(vec![n(2), n(7), n(2)]),
            ])
        };
        let parameter = || {
            Array(vec![Array(vec![
                text("amount"),
                text("uint"),
                text(if minutes { "minutes" } else { "one" }),
                n(width),
            ])])
        };
        let descriptor = encode(&Array(vec![
            text(iri),
            Array(vec![text(program), pin(code)]),
            text("run"),
            text(runtime),
            n(if matches!(descriptor, Descriptor::WrongAbi) {
                2
            } else {
                1
            }),
            Array(vec![
                text("https://example.org/definition"),
                pin(&definition),
            ]),
            pin(if matches!(descriptor, Descriptor::StaleSchema) {
                b"different schema"
            } else {
                &schema
            }),
            pin(&layout),
            parameter(),
            parameter(),
            if matches!(descriptor, Descriptor::UnknownImport) {
                Array(vec![
                    text("read"),
                    text("input"),
                    text("other"),
                    text("write"),
                    text("output"),
                ])
            } else if minutes {
                Array(vec![
                    text("read"),
                    text("input"),
                    text("write"),
                    text("output"),
                ])
            } else {
                Array(vec![
                    text("read"),
                    text("input"),
                    text("write"),
                    text("effect"),
                    text("output"),
                ])
            },
            range(),
            range(),
            if minutes {
                Array(vec![])
            } else {
                Array(vec![text("notify")])
            },
            Array(vec![n(1 << 20); 5]),
        ]));
        let blob = if missing {
            ValueName::of(code).digest
        } else {
            writer.add_blob(code, None).unwrap()
        };
        let id = writer.add_executable(&descriptor).unwrap();
        if let Some(suppressed) = suppress_duplicate {
            let name = rdf.intern_term(Term::Iri(iri.into())).unwrap();
            let frame = writer.add_executable(&descriptor).unwrap();
            let duplicate = || Binding {
                term: ResolvedLeaf::Named(name),
                referent: Referent::Frame(frame),
            };
            links.bindings.push(duplicate());
            if suppressed {
                links
                    .add_suppression(crate::v2::Suppression::Binding(duplicate()))
                    .unwrap();
            }
        }
        if indexed {
            executable::add_indexes(&mut writer, code, blob);
        }
        for (name, referent) in [(program, Referent::Blob(blob)), (iri, Referent::Frame(id))] {
            links.bindings.push(Binding {
                term: ResolvedLeaf::Named(rdf.intern_term(Term::Iri(name.into())).unwrap()),
                referent,
            });
        }
    }
    writer.add_rdf_with_references(&rdf, &links).unwrap();
    let release = writer.add_commit().unwrap();
    (
        writer,
        Admission {
            release,
            definition: ValueName::of(&definition),
            previous: None,
        },
    )
}

fn edit<'a>(admission: Admission, changes: &'a [Change<'a>]) -> Request<'a> {
    Request {
        release: admission.release,
        definition: admission.definition,
        expected: 0,
        invocation: [0x41; 32],
        actor: [0x42; 32],
        audience: [0x43; 32],
        action: super::Action::Changes(changes),
    }
}

#[derive(Clone)]
struct File {
    data: Vec<u8>,
    head: Head,
    protected: u64,
    identity: u8,
    fence: Option<u8>,
    lose_on_barrier: Option<usize>,
    lose_on_write: Option<usize>,
    reads: u64,
    writes: usize,
    bytes: u64,
    fail_write: Option<usize>,
    stop_after: Option<usize>,
    unreadable: Option<usize>,
    status: bool,
    flushes: usize,
    fail_flush: Option<usize>,
    read_error: Option<io::ErrorKind>,
    receipt_revoked: Option<std::rc::Rc<std::cell::Cell<bool>>>,
    guest: Option<super::guest::Grant<'static>>,
    flush_after: Option<usize>,
}

impl File {
    fn new(bytes: &[u8], head: &Head) -> Self {
        Self {
            data: bytes.to_vec(),
            head: *head,
            protected: 0,
            identity: 1,
            fence: None,
            lose_on_barrier: None,
            lose_on_write: None,
            reads: 0,
            writes: 0,
            bytes: 0,
            fail_write: None,
            stop_after: None,
            unreadable: None,
            status: false,
            flushes: 0,
            fail_flush: None,
            read_error: None,
            receipt_revoked: None,
            guest: None,
            flush_after: None,
        }
    }
}

impl Storage for File {
    fn guest(&self, _: &Request<'_>) -> Result<super::guest::Grant<'_>, Error> {
        self.guest.ok_or(Error::Denied)
    }

    fn continuity(&self, _: super::Authority<'_>) -> Result<Option<super::Continuity>, Error> {
        Ok(self.fence.map(|value| super::Continuity {
            fence: [value; 32],
            version: ValueName::of(&self.data).digest,
        }))
    }
    fn check(&self, authority: super::Authority<'_>) -> Result<FilePin, Error> {
        let (actor, audience) = match authority {
            super::Authority::Edit(edit) => (edit.actor, edit.audience),
            super::Authority::Freeze(export) => (export.actor, export.audience),
        };
        let authorized = match authority {
            super::Authority::Edit(request)
                if matches!(request.action, super::Action::Invoke(_)) =>
            {
                actor == [0x61; 32] && audience == [0x62; 32]
            }
            _ => actor == [0x42; 32] && audience == [0x43; 32],
        };
        if !authorized {
            return Err(Error::Denied);
        }
        Ok(FilePin {
            identity: [self.identity; 32],
            length: self.data.len() as u64,
            protected: self.protected,
        })
    }
    fn grant(&self, _: &Request<'_>, access: Access) -> Result<(), Error> {
        if (self.status && access.field == 1 && access.value.bits == 2)
            || access.value.bits == 16
                && ((access.field == 2 && access.presence.is_none())
                    || (access.field == 1 && self.fence.is_some() && access.presence.is_some()))
        {
            Ok(())
        } else {
            Err(Error::Denied)
        }
    }
    fn current(&self, head: &Head) -> Result<(), Error> {
        if *head == self.head {
            Ok(())
        } else {
            Err(Error::Mismatch)
        }
    }
    fn read(&mut self, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
        if let Some(cause) = self.read_error {
            return Err(cause.into());
        }
        let start = usize::try_from(offset).unwrap();
        if self
            .unreadable
            .is_some_and(|at| (start..start + bytes.len()).contains(&at))
        {
            return Err(io::Error::other("unavailable decision"));
        }
        self.reads += bytes.len() as u64;
        bytes.copy_from_slice(&self.data[start..start + bytes.len()]);
        Ok(())
    }
    fn write(&mut self, pin: FilePin, offset: u64, bytes: &[u8]) -> io::Result<()> {
        assert_eq!(pin.identity, [self.identity; 32]);
        assert!(offset >= self.protected);
        self.writes += 1;
        if self.lose_on_write == Some(self.writes) {
            self.fence = None;
        }
        let start = usize::try_from(offset).unwrap();
        if self.fail_write == Some(self.writes) {
            let half = bytes.len() / 2;
            self.data[start..start + half].copy_from_slice(&bytes[..half]);
            return Err(io::Error::other("interrupted field"));
        }
        self.data[start..start + bytes.len()].copy_from_slice(bytes);
        self.bytes += bytes.len() as u64;
        if self.flush_after == Some(start + bytes.len()) {
            self.barrier(pin)?;
        }
        if self.stop_after == Some(start + bytes.len()) {
            return Err(io::Error::other("interrupted after field"));
        }
        Ok(())
    }
    fn barrier(&mut self, _: FilePin) -> io::Result<()> {
        self.flushes += 1;
        if self.lose_on_barrier == Some(self.flushes) {
            self.fence = None;
        }
        if self.fail_flush == Some(self.flushes) {
            return Err(io::Error::other("lost barrier reply"));
        }
        Ok(())
    }
}

#[test]
fn a_retry_needs_the_durable_decision_and_cannot_write() {
    let (prefix, pins) = fixture(false);
    let release = Release::admit(&prefix, pins, ReadLimits::default(), &mut meter()).unwrap();
    let initial = release.initialize(Protection::Clear, &mut meter()).unwrap();
    let base = initial
        .verify_installation(&release, initial.bytes(), None, &mut meter())
        .unwrap();
    assert_eq!(base.reserved(), 954);
    assert!(matches!(
        Release::admit(initial.bytes(), pins, ReadLimits::default(), &mut meter()),
        Err(Error::Invalid)
    ));
    let mut file = File::new(initial.bytes(), &base.head());
    let edits = [Change {
        field: 2,
        index: 7,
        value: Some(&[46, 0]),
    }];
    let request = edit(pins, &edits);
    let old_validator = super::representation_pin(&file.data, &mut meter()).unwrap();
    for boundary in 1..=6 {
        let mut interrupted = file.clone();
        interrupted.fail_write = Some(boundary);
        assert!(matches!(
            release.transact(
                &mut interrupted,
                &request,
                Mode::Submit,
                Protection::Clear,
                &mut meter()
            ),
            Err(Failure::Indeterminate(_))
        ));
        let recovered = release
            .recover(&interrupted.data, None, &mut meter())
            .unwrap();
        assert_eq!(recovered.head().generation, 0);
        assert_eq!(recovered.image.as_bytes()[30], 44);
        assert_ne!(
            super::representation_pin(&interrupted.data, &mut meter()).unwrap(),
            old_validator
        );
    }
    for barrier in 1..=3 {
        let mut interrupted = file.clone();
        interrupted.fail_flush = Some(barrier);
        assert!(matches!(
            release.transact(
                &mut interrupted,
                &request,
                Mode::Submit,
                Protection::Clear,
                &mut meter()
            ),
            Err(Failure::Indeterminate(_))
        ));
        let mut restarted = File::new(&interrupted.data, &base.head());
        let outcome = release.transact(
            &mut restarted,
            &request,
            Mode::Resolve,
            Protection::Clear,
            &mut meter(),
        );
        assert_eq!(restarted.writes, 0);
        if barrier == 3 {
            let Ok(found) = outcome else {
                panic!("decision survived restart")
            };
            assert!(found.recovered);
            assert_eq!(found.head.generation, 1);
            assert_eq!((found.written, restarted.flushes), (0, 1));
            // The deciding flush failed after all three ranges reached
            // storage. No retry may repair, overwrite or reissue the edit.
            let mut retry = File::new(&interrupted.data, &base.head());
            retry.fail_flush = Some(1);
            assert!(matches!(
                release.transact(
                    &mut retry,
                    &request,
                    Mode::Submit,
                    Protection::Clear,
                    &mut meter()
                ),
                Err(Failure::Indeterminate(Error::Storage(_)))
            ));
            assert_eq!((retry.writes, retry.flushes), (0, 1));
            let page = base.extents.get(Bank::One, 0).unwrap();
            let decision = base.extents.get(Bank::One, 2).unwrap();
            for lost in [false, true] {
                let mut crash = File::new(&interrupted.data, &base.head());
                if lost {
                    let range = decision.start..decision.end;
                    crash.data[range.clone()].copy_from_slice(&initial.bytes()[range]);
                } else {
                    crash.data[page.payload] ^= 1;
                }
                let outcome = release.transact(
                    &mut crash,
                    &request,
                    Mode::Resolve,
                    Protection::Clear,
                    &mut meter(),
                );
                assert_eq!((crash.writes, crash.flushes), (0, 1));
                assert!(matches!(
                    (lost, outcome),
                    (true, Err(Failure::Indeterminate(Error::Unproven)))
                        | (false, Err(Failure::Indeterminate(Error::Invalid)))
                ));
            }
        } else {
            assert!(matches!(
                outcome,
                Err(Failure::Indeterminate(Error::Unproven))
            ));
        }
    }
    file.protected = file.data.len() as u64;
    assert!(matches!(
        release.transact(
            &mut file,
            &request,
            Mode::Submit,
            Protection::Clear,
            &mut meter()
        ),
        Err(Failure::Refused(Error::Denied))
    ));
    assert_eq!(file.writes, 0);
    file.protected = prefix.len() as u64;
    let mut used = meter();
    let Ok(next) = release.transact(
        &mut file,
        &request,
        Mode::Submit,
        Protection::Clear,
        &mut used,
    ) else {
        panic!("checked publication")
    };
    assert_eq!(
        (next.written, file.bytes, used.charges()[Resource::Written]),
        (337, 337, 337)
    );
    assert_eq!(&file.data[..prefix.len()], prefix);
    let current = release.recover(&file.data, None, &mut meter()).unwrap();
    assert_eq!(current.head(), next.head);
    assert!(matches!(
        release.read(&current, 2, 7, |_, _| Err(Error::Denied), &mut meter()),
        Err(Error::Denied)
    ));
    let value = release
        .read(
            &current,
            2,
            7,
            |head, access| {
                if head == next.head
                    && access.field == 2
                    && access.index == 7
                    && access.value.bits == 16
                {
                    Ok(())
                } else {
                    Err(Error::Denied)
                }
            },
            &mut meter(),
        )
        .unwrap();
    assert!(matches!(
        value,
        Some(purrdf_model::layout::Value::Unsigned(46))
    ));
    let export = super::Export {
        actor: request.actor,
        audience: request.audience,
        expected: next.head,
    };
    // A locally verified publication has not advanced the external witness.
    assert!(matches!(
        release.freeze(&mut file, &export, None, &mut meter()),
        Err(Failure::Refused(Error::Mismatch))
    ));
    file.head = next.head;
    file.head.manifest.digest[0] ^= 1;
    assert!(matches!(
        release.freeze(&mut file, &export, None, &mut meter()),
        Err(Failure::Refused(Error::Mismatch))
    ));
    file.head = next.head;
    file.fail_flush = Some(file.flushes + 1);
    assert!(matches!(
        release.freeze(&mut file, &export, None, &mut meter()),
        Err(Failure::Indeterminate(Error::Storage(_)))
    ));
    file.fail_flush = None;
    let frozen = release
        .freeze(&mut file, &export, None, &mut meter())
        .unwrap();
    let [(image, data), (manifest, record)] = frozen.objects();
    assert_eq!(data, current.image.as_bytes());
    assert_eq!(image, ValueName::of(data));
    assert_eq!(manifest, ValueName::of(record));
    assert_eq!(manifest, next.head.manifest);
    assert_eq!(
        (current.pages()[0].bank, current.pages()[1].bank),
        (Bank::One, Bank::Zero)
    );
    let writes = file.writes;
    for mode in [Mode::Resolve, Mode::Submit] {
        let Ok(retry) =
            release.transact(&mut file, &request, mode, Protection::Clear, &mut meter())
        else {
            panic!("retry")
        };
        assert_eq!(retry.head, next.head);
        assert!(retry.recovered);
        assert_eq!(file.writes, writes);
    }
    let other = [Change {
        field: 2,
        index: 7,
        value: Some(&[48, 0]),
    }];
    let mut second = Request {
        action: super::Action::Changes(&other),
        ..request
    };
    assert!(matches!(
        release.transact(
            &mut file,
            &second,
            Mode::Resolve,
            Protection::Clear,
            &mut meter()
        ),
        Err(Failure::Refused(Error::Conflict))
    ));
    second.invocation = [2; 32];
    assert!(matches!(
        release.transact(
            &mut file,
            &second,
            Mode::Submit,
            Protection::Clear,
            &mut meter()
        ),
        Err(Failure::Refused(Error::Stale))
    ));
    second.expected = 1;
    file.fail_flush = Some(file.flushes + 2);
    assert!(matches!(
        release.transact(
            &mut file,
            &second,
            Mode::Submit,
            Protection::Clear,
            &mut meter()
        ),
        Err(Failure::Indeterminate(_))
    ));
    let selected = release.recover(&file.data, None, &mut meter()).unwrap();
    assert_eq!(selected.head(), next.head);
    assert!(!selected.lost_redundancy());
    assert_eq!(selected.image.as_bytes()[30], 46);
    assert_eq!(
        release
            .freeze(&mut file, &export, None, &mut meter())
            .unwrap()
            .objects(),
        frozen.objects()
    );
    file.data[current.extents.get(Bank::One, 0).unwrap().payload] ^= 1;
    assert!(matches!(
        release.recover(&file.data, None, &mut meter()),
        Err(Error::Invalid)
    ));
}

#[test]
fn atomic_two_page_publication_and_equal_image_receipts() {
    let (prefix, pins) = fixture(false);
    let release = Release::admit(&prefix, pins, ReadLimits::default(), &mut meter()).unwrap();
    let initial = release.initialize(Protection::Clear, &mut meter()).unwrap();
    let head = release
        .recover(initial.bytes(), None, &mut meter())
        .unwrap()
        .head();
    let mut file = File::new(initial.bytes(), &head);
    let changes = [
        Change {
            field: 2,
            index: 7,
            value: Some(&[46, 0]),
        },
        Change {
            field: 2,
            index: 16,
            value: Some(&[17, 0]),
        },
    ];
    let request = edit(pins, &changes);
    let mut too_large = file.clone();
    too_large
        .data
        .resize(usize::try_from(release.maximum).unwrap() + 1, 0);
    too_large.read_error = Some(io::ErrorKind::PermissionDenied);
    assert!(matches!(
        release.transact(
            &mut too_large,
            &request,
            Mode::Submit,
            Protection::Clear,
            &mut meter()
        ),
        Err(Failure::Refused(Error::Mismatch))
    ));
    for kind in [
        io::ErrorKind::UnexpectedEof,
        io::ErrorKind::PermissionDenied,
    ] {
        file.read_error = Some(kind);
        let result = release.transact(
            &mut file,
            &request,
            Mode::Resolve,
            Protection::Clear,
            &mut meter(),
        );
        let Err(Failure::Indeterminate(cause)) = result else {
            panic!("unprovable selection")
        };
        match (kind, cause) {
            (io::ErrorKind::UnexpectedEof, Error::ShortRead(cause))
            | (io::ErrorKind::PermissionDenied, Error::Storage(cause)) => {
                assert_eq!(cause.kind(), kind);
            }
            _ => panic!("storage classification"),
        }
    }
    file.read_error = None;
    let mut limits = meter().limits();
    limits[Resource::Written] = 476;
    assert!(matches!(
        release.transact(
            &mut file,
            &request,
            Mode::Submit,
            Protection::Clear,
            &mut Meter::new(limits)
        ),
        Err(Failure::Refused(Error::Capacity {
            resource: Resource::Written,
            requested: 477
        }))
    ));
    assert_eq!(file.writes, 0);
    let mut torn = file.clone();
    torn.fail_write = Some(4);
    assert!(matches!(
        release.transact(
            &mut torn,
            &request,
            Mode::Submit,
            Protection::Clear,
            &mut meter()
        ),
        Err(Failure::Indeterminate(_))
    ));
    assert_eq!(
        release
            .recover(&torn.data, None, &mut meter())
            .unwrap()
            .head(),
        head
    );
    limits[Resource::Written] = 477;
    let mut exact = meter();
    let mut control = file.clone();
    release
        .transact(
            &mut control,
            &request,
            Mode::Submit,
            Protection::Clear,
            &mut exact,
        )
        .unwrap();
    assert_eq!(
        exact.charges()[Resource::Written],
        limits[Resource::Written]
    );
    limits = exact.charges();
    let mut short = limits;
    short[Resource::Work] -= 1;
    assert!(matches!(
        release.transact(
            &mut file,
            &request,
            Mode::Submit,
            Protection::Clear,
            &mut Meter::new(short)
        ),
        Err(Failure::Refused(Error::Capacity {
            resource: Resource::Work,
            ..
        }))
    ));
    assert_eq!(file.writes, 0);
    let Ok(both) = release.transact(
        &mut file,
        &request,
        Mode::Submit,
        Protection::Clear,
        &mut Meter::new(limits),
    ) else {
        panic!("exact capacity for both pages")
    };
    assert_eq!((both.changed, both.written), (2, 477));
    file.head = both.head;
    let same = Request {
        expected: 1,
        invocation: [0x44; 32],
        ..request
    };
    let Ok(unchanged) = release.transact(
        &mut file,
        &same,
        Mode::Submit,
        Protection::Clear,
        &mut meter(),
    ) else {
        panic!("an unchanged image still has a new decision")
    };
    assert_eq!((unchanged.changed, unchanged.written), (0, 201));
    assert_eq!(unchanged.head.image, both.head.image);
    assert_ne!(unchanged.head.identifier, both.head.identifier);
    assert_eq!(unchanged.head.generation, 2);
    let verified = release.recover(&file.data, None, &mut meter()).unwrap();
    let bytes = verified.image.as_bytes();
    assert_eq!([bytes[30], bytes[66]], [46, 17]);
    assert!(verified.pages().iter().all(|page| page.generation == 1));
    let writes = file.writes;
    file.fail_flush = Some(file.flushes + 1);
    assert!(matches!(
        release.transact(
            &mut file,
            &same,
            Mode::Resolve,
            Protection::Clear,
            &mut meter()
        ),
        Err(Failure::Indeterminate(Error::Storage(_)))
    ));
    assert_eq!(file.writes, writes);
    // The manifest grows by one octet at generation 24 even though
    // neither the page data nor the decision extent changes.
    file.fail_flush = None;
    file.head = unchanged.head;
    for expected in 2..=23 {
        let edit = Request {
            expected,
            invocation: [u8::try_from(expected).unwrap(); 32],
            ..request
        };
        let mut used = meter();
        let mut copy = file.clone();
        let control = release
            .transact(&mut copy, &edit, Mode::Submit, Protection::Clear, &mut used)
            .unwrap();
        if expected == 23 {
            assert_eq!(control.head.manifest.length, file.head.manifest.length + 1);
            let mut short = used.charges();
            short[Resource::Hashed] -= 1;
            let before = file.writes;
            assert!(matches!(
                release.transact(
                    &mut file,
                    &edit,
                    Mode::Submit,
                    Protection::Clear,
                    &mut Meter::new(short)
                ),
                Err(Failure::Refused(Error::Capacity {
                    resource: Resource::Hashed,
                    ..
                }))
            ));
            assert_eq!(file.writes, before);
            let exact = release
                .transact(
                    &mut file,
                    &edit,
                    Mode::Submit,
                    Protection::Clear,
                    &mut Meter::new(used.charges()),
                )
                .unwrap();
            assert_eq!(exact.head, control.head);
        }
        file = copy;
        file.head = control.head;
    }
}

#[derive(Default)]
struct Ledger {
    assignment: u8,
    encryptions: u64,
    attempts: u64,
    failures: u64,
    unknown: bool,
    losses: usize,
    last: Option<super::CustodyReport>,
}

impl Reservations for Ledger {
    fn remaining(&self) -> (Option<u64>, Option<u64>) {
        (
            super::ENCRYPTIONS.checked_sub(self.encryptions),
            (!self.unknown).then_some(super::FAILURES - self.failures),
        )
    }
    fn report(&mut self, observation: super::CustodyReport) {
        if let Some(bank) = observation.lost {
            assert_eq!(bank, Bank::Zero);
            self.losses += 1;
        }
        self.last = Some(observation);
    }
    fn encryptions(&mut self, count: u64) -> io::Result<bool> {
        if self.encryptions + count > super::ENCRYPTIONS {
            return Ok(false);
        }
        self.encryptions += count;
        Ok(true)
    }
    fn opening(&mut self) -> io::Result<Option<u64>> {
        if self.failures >= super::FAILURES {
            return Ok(None);
        }
        self.attempts += 1;
        self.failures += 1;
        Ok(Some(self.attempts))
    }
    fn verified(&mut self, token: u64) -> io::Result<()> {
        assert_eq!(token, self.attempts);
        self.failures -= 1;
        Ok(())
    }
}

fn epoch(ledger: &mut Ledger) -> EpochKey<'_> {
    EpochKey::new(
        [0x20; 32],
        SecretArray::new([0x30; 32]),
        ledger,
        super::Thresholds::new(1, 3).unwrap(),
    )
}

#[test]
fn private_slots_count_authentication_separately_from_outer_damage() {
    let (prefix, pins) = fixture(true);
    let release = Release::admit(&prefix, pins, ReadLimits::default(), &mut meter()).unwrap();
    let mut ledger = Ledger::default();
    let mut salt = 0;
    let mut entropy = || {
        salt += 1;
        Ok([salt; 32])
    };
    let initial = release
        .initialize(
            Protection::Private {
                key: &mut epoch(&mut ledger),
                entropy: &mut entropy,
            },
            &mut meter(),
        )
        .unwrap();
    assert_eq!((ledger.encryptions, ledger.attempts), (6, 6));
    let base = initial
        .verify_installation(
            &release,
            initial.bytes(),
            Some(&mut epoch(&mut ledger)),
            &mut meter(),
        )
        .unwrap();
    assert_eq!(base.reserved(), 2400);
    let mut file = File::new(initial.bytes(), &base.head());
    let edits = [Change {
        field: 2,
        index: 7,
        value: Some(&[46, 0]),
    }];
    let request = edit(pins, &edits);
    let outcome = release.transact(
        &mut file,
        &request,
        Mode::Submit,
        Protection::Private {
            key: &mut epoch(&mut ledger),
            entropy: &mut || Err(crate::writer::RandomnessError::new("entropy unavailable")),
        },
        &mut meter(),
    );
    assert!(matches!(outcome, Err(Failure::Refused(Error::Entropy(_)))));
    assert_eq!((ledger.encryptions, file.writes), (8, 0));
    // The whole reservation remains spent even when the first salt fails.
    ledger.encryptions = super::ENCRYPTIONS - 2;
    let outcome = release.transact(
        &mut file,
        &request,
        Mode::Submit,
        Protection::Private {
            key: &mut epoch(&mut ledger),
            entropy: &mut entropy,
        },
        &mut meter(),
    );
    let Ok(head) = outcome else {
        panic!("private publication")
    };
    assert_eq!(
        (
            ledger.encryptions,
            ledger.failures,
            file.bytes,
            head.written
        ),
        (super::ENCRYPTIONS, 0, 800, 800)
    );
    let old = base.extents.get(Bank::Zero, 2).unwrap();
    file.head = head.head;
    let prior_writes = file.writes;
    let next = Request {
        expected: 1,
        invocation: [0x45; 32],
        ..request
    };
    assert!(matches!(
        release.transact(
            &mut file,
            &next,
            Mode::Submit,
            Protection::Private {
                key: &mut epoch(&mut ledger),
                entropy: &mut entropy,
            },
            &mut meter()
        ),
        Err(Failure::Refused(Error::KeyCapacity))
    ));
    assert_eq!(file.writes, prior_writes);
    let export = super::Export {
        actor: request.actor,
        audience: request.audience,
        expected: head.head,
    };
    let frozen = release
        .freeze(
            &mut file,
            &export,
            Some(&mut epoch(&mut ledger)),
            &mut meter(),
        )
        .unwrap();
    assert_eq!(frozen.objects()[0].1[30], 46);
    assert_eq!(frozen.objects()[1].0, head.head.manifest);
    file.data[old.payload] ^= 1;
    let before = ledger.attempts;
    let selected = release
        .recover(&file.data, Some(&mut epoch(&mut ledger)), &mut meter())
        .unwrap();
    assert!(selected.lost_redundancy());
    assert_eq!(selected.head(), head.head);
    assert_eq!(ledger.attempts - before, 3);
    assert_eq!(ledger.losses, 0);
    let prior = ledger.attempts;
    ledger.unknown = true;
    assert!(matches!(
        release.recover(&file.data, Some(&mut epoch(&mut ledger)), &mut meter()),
        Err(Error::KeyCapacity)
    ));
    assert_eq!(ledger.attempts, prior);
    assert_eq!(ledger.last.unwrap().failures, super::Allowance::Unknown);
    ledger.unknown = false;
    let stored = &file.data[old.payload..old.payload + old.address.length];
    let parts = old
        .prepare(&file.data, stored, &base.extents.opener, &mut meter())
        .unwrap();
    let (digest, id) = (parts.digest, parts.identifier);
    file.data[old.digest..old.digest + 32].copy_from_slice(&digest);
    file.data[old.identifier..old.identifier + 32].copy_from_slice(&id);
    ledger.failures = 1020;
    for expected in [1021, 1022] {
        let reread = release
            .recover(&file.data, Some(&mut epoch(&mut ledger)), &mut meter())
            .unwrap();
        assert_eq!(reread.head(), head.head);
        assert!(reread.lost_redundancy());
        assert_eq!(ledger.failures, expected);
        let observed = ledger.last.unwrap();
        assert_eq!(
            observed.failures,
            super::Allowance::Warning(1024 - expected)
        );
        assert_eq!(observed.encryptions, super::Allowance::Warning(0));
    }
    ledger.failures = 1023;
    assert!(matches!(
        release.recover(&file.data, Some(&mut epoch(&mut ledger)), &mut meter()),
        Err(Error::KeyCapacity)
    ));
    assert_eq!(ledger.failures, 1024);
    assert_eq!(ledger.losses, 3);
}
