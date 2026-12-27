// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! In-memory P12 write, freeze and recovery for a fixed image.
//! One exclusive owner. Barriers order calls without simulating durable I/O.
//! The direct edit omits integrity and recovery. The immutable append
//! receives an already verified image and manifest.

use purrdf_gts::v2::{
    Binding, RdfFold, ReadGraph, ReadLimits, ReferenceFold, Referent, ResolvedLeaf, SegmentWriter,
    Term, ValueName,
    state::{
        Access, Action, Admission, Authority, Change, Charges, Continuity, Error, Export, FilePin,
        Frozen, Head, Meter, Method, Mode, Protection, Release, Request, Resource, Session,
        Storage,
    },
};
use purrdf_lex::cbor::{
    Value::{self, Array, Bytes, Text},
    encode,
};
use purrdf_testkit::bench::{Bench, BenchmarkId, bench_group, bench_main, black_box};
use std::io;
use thin_rust_alloc_probe::{CountingAllocator, CurrentThreadWindow};

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

fn meter() -> Meter {
    Meter::new(Charges {
        values: [1 << 27; 10],
    })
}

fn release_bytes(size: usize, page: usize, packed: bool) -> (Vec<u8>, Admission, Vec<u8>) {
    let n = |x: u64| Value::from(x);
    let label = |s: &str| Text(s.into());
    let none = || Array(vec![n(1)]);
    let bound = |x: u64| Array(vec![n(2), Bytes(x.to_le_bytes().to_vec())]);
    let pin = |body: &[u8]| {
        Array(vec![
            Array(vec![n(1), Bytes(ValueName::of(body).digest.to_vec())]),
            n(body.len() as u64),
        ])
    };
    let mut image = vec![0; size];
    if packed {
        image[64] = 0xf3;
    }
    let dictionary = encode(&Array(vec![
        Array(vec![n(0), label("waiting")]),
        Array(vec![n(1), label("ready")]),
        Array(vec![n(3), label("done")]),
    ]));
    let width = if packed { 2 } else { 64 };
    let schema = encode(&Array(vec![Array(vec![
        n(1),
        label(if packed { "status" } else { "counter" }),
        label("one"),
        label(if packed { "enum" } else { "uint" }),
        n(size as u64 * 8 / width),
        bound(0),
        bound(if packed { 3 } else { u64::MAX }),
        if packed {
            Array(vec![n(2), pin(&dictionary)])
        } else {
            none()
        },
    ])]));
    let layout = encode(&Array(vec![Array(vec![
        n(1),
        n(0),
        n(width),
        n(width),
        none(),
    ])]));
    let definition = encode(&Array(vec![
        label("gts2 state"),
        n(1),
        Bytes(vec![7; 32]),
        n(0),
        pin(&schema),
        pin(&layout),
        pin(&image),
        Array(vec![n(page as u64); size / page]),
        Array(vec![label("clear"), none()]),
        none(),
    ]));
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    let mut rdf = RdfFold::default();
    let mut references = ReferenceFold::default();
    for (name, body) in [
        ("layout", &layout),
        ("schema", &schema),
        ("image", &image),
        ("definition", &definition),
        ("dictionary", &dictionary),
    ] {
        if name == "dictionary" && !packed {
            continue;
        }
        let iri = Term::Iri(format!("https://example.org/{name}").into());
        references.bindings.push(Binding {
            term: ResolvedLeaf::Named(rdf.intern_term(iri).unwrap()),
            referent: Referent::Blob(writer.add_blob(body, None).unwrap()),
        });
    }
    writer.add_rdf_with_references(&rdf, &references).unwrap();
    let pins = Admission {
        release: writer.add_commit().unwrap(),
        definition: ValueName::of(&definition),
        previous: None,
    };
    (writer.into_inner(), pins, image)
}

struct Memory {
    bytes: Vec<u8>,
    trusted: Head,
    read: usize,
    written: usize,
    barriers: usize,
    version: Option<u64>,
}

impl Storage for Memory {
    // Simulate protected storage metadata. This benchmark does not
    // establish durability or detect latent corruption on a real device.
    fn continuity(&self, _: Authority<'_>) -> Result<Option<Continuity>, Error> {
        Ok(self.version.map(|number| {
            let mut version = [0; 32];
            version[..8].copy_from_slice(&number.to_le_bytes());
            Continuity {
                fence: [77; 32],
                version,
            }
        }))
    }
    fn check(&self, authority: Authority<'_>) -> Result<FilePin, Error> {
        let (actor, audience) = match authority {
            Authority::Edit(e) => (e.actor, e.audience),
            Authority::Freeze(e) => (e.actor, e.audience),
        };
        if actor != [2; 32] || audience != [3; 32] {
            return Err(Error::Denied);
        }
        Ok(FilePin {
            identity: [5; 32],
            length: self.bytes.len() as u64,
            protected: 0,
        })
    }
    fn grant(&self, _: &Request<'_>, access: Access) -> Result<(), Error> {
        if access.field == 1
            && matches!((access.index, access.value.bits), (257, 2) | (8 | 248, 64))
        {
            Ok(())
        } else {
            Err(Error::Denied)
        }
    }
    fn current(&self, head: &Head) -> Result<(), Error> {
        if head == &self.trusted {
            Ok(())
        } else {
            Err(Error::Mismatch)
        }
    }
    fn read(&mut self, position: u64, output: &mut [u8]) -> io::Result<()> {
        let start = usize::try_from(position).unwrap();
        self.read += output.len();
        output.copy_from_slice(&self.bytes[start..start + output.len()]);
        Ok(())
    }
    fn write(&mut self, _: FilePin, position: u64, bytes: &[u8]) -> io::Result<()> {
        let start = usize::try_from(position).unwrap();
        self.written += bytes.len();
        if let Some(number) = &mut self.version {
            *number += 1;
        }
        self.bytes[start..start + bytes.len()].copy_from_slice(bytes);
        Ok(())
    }
    fn barrier(&mut self, _: FilePin) -> io::Result<()> {
        self.barriers += 1;
        Ok(())
    }
}

fn direct(image: &mut [u8], packed: bool) {
    if packed {
        image[64] = (image[64] & !0x0c) | 0x04;
    } else {
        image[64..72].copy_from_slice(&1_u64.to_le_bytes());
    }
}

fn append(frozen: &Frozen) -> Vec<u8> {
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    for (pin, body) in frozen.objects() {
        assert_eq!(writer.add_blob(body, None).unwrap(), pin.digest);
    }
    writer.add_commit().unwrap();
    writer.into_inner()
}

fn measure(bench: &mut Bench, page: usize, packed: bool) {
    let (prefix, pins, mut image) = release_bytes(256, page, packed);
    let release = Release::admit(&prefix, pins, ReadLimits::default(), &mut meter()).unwrap();
    let initial = release.initialize(Protection::Clear, &mut meter()).unwrap();
    let base = release
        .recover(initial.bytes(), None, &mut meter())
        .unwrap();
    let mut file = Memory {
        bytes: initial.bytes().to_vec(),
        trusted: base.head(),
        read: 0,
        written: 0,
        barriers: 0,
        version: None,
    };
    let change = Change {
        field: 1,
        index: if packed { 257 } else { 8 },
        value: Some(if packed {
            &[1]
        } else {
            &[1, 0, 0, 0, 0, 0, 0, 0]
        }),
    };
    let request = Request {
        release: pins.release,
        definition: pins.definition,
        expected: 0,
        invocation: [1; 32],
        actor: [2; 32],
        audience: [3; 32],
        action: Action::Changes(&[change]),
    };
    let update = |file: &mut Memory, used: &mut Meter| {
        release
            .transact(file, &request, Mode::Submit, Protection::Clear, used)
            .unwrap()
    };
    let mut write_meter = meter();
    let window = CurrentThreadWindow::open();
    let result = update(&mut file, &mut write_meter);
    let allocations = window.close();
    assert_eq!(result.written, file.written as u64);
    assert_eq!(file.barriers, 3);
    let read = file.read;
    let mut recovery = meter();
    let selected = release.recover(&file.bytes, None, &mut recovery).unwrap();
    assert_eq!(selected.head(), result.head);
    file.trusted = result.head;
    let export = Export {
        actor: request.actor,
        audience: request.audience,
        expected: result.head,
    };
    let mut freeze = meter();
    let frozen = release
        .freeze(&mut file, &export, None, &mut freeze)
        .unwrap();
    let mut expected = image.clone();
    direct(&mut expected, packed);
    assert_eq!(frozen.objects()[0].1, expected);
    let suffix = append(&frozen);
    let combined = [prefix.as_slice(), suffix.as_slice()].concat();
    let ReadGraph::Second(graph) =
        purrdf_gts::v2::read(&combined, purrdf_gts::v2::ReadCapacity::default()).unwrap()
    else {
        panic!("generation 2")
    };
    graph.require_current_registry().unwrap();
    assert_eq!(graph.left_out, 0);
    assert!(graph.invalid_commits.is_empty() && graph.frame_failures.is_empty());
    for (pin, _) in frozen.objects() {
        assert!(graph.blobs.iter().any(|blob| blob.name == pin));
    }
    let shape = if packed { "packed" } else { "aligned" };
    let case = format!("{shape}-{page}");
    println!(
        "case={case} storage=memory journal=0 file={} mutable={} write={} read={read} hash={} barriers=3 recovery_read={} recovery_hash={} freeze_read={} freeze_hash={} append={} direct_write={} allocation={allocations}",
        file.bytes.len(),
        base.reserved(),
        file.written,
        write_meter.charges()[Resource::Hashed],
        recovery.charges()[Resource::Recovery],
        recovery.charges()[Resource::Hashed],
        file.read - read,
        freeze.charges()[Resource::Hashed],
        suffix.len(),
        if packed { 1 } else { 8 }
    );
    let mut group = bench.benchmark_group("gts_v2_state");
    group.bench_function(BenchmarkId::new("freeze", &case), |b| {
        b.iter(|| {
            black_box(
                release
                    .freeze(&mut file, &export, None, &mut meter())
                    .unwrap(),
            )
        });
    });
    group.bench_function(BenchmarkId::new("recover", &case), |b| {
        b.iter(|| black_box(release.recover(&file.bytes, None, &mut meter()).unwrap()));
    });
    group.bench_function(BenchmarkId::new("append", &case), |b| {
        b.iter(|| black_box(append(&frozen)));
    });
    group.bench_function(BenchmarkId::new("direct", &case), |b| {
        b.iter(|| direct(black_box(&mut image), packed));
    });
    file.trusted = base.head();
    group.bench_function(BenchmarkId::new("reset_and_submit", &case), |b| {
        b.iter(|| {
            file.bytes.copy_from_slice(initial.bytes());
            black_box(update(&mut file, &mut meter()))
        });
    });
    group.finish();
}
// Every measured operation changes one page and advances the decision.
// The initial publication is identical in all three modes.
fn repeated(bench: &mut Bench, pages: usize) {
    let size = pages * 64;
    let (prefix, pins, _) = release_bytes(size, 64, false);
    let release = Release::admit(&prefix, pins, ReadLimits::default(), &mut meter()).unwrap();
    let initial = release.initialize(Protection::Clear, &mut meter()).unwrap();
    let base = release
        .recover(initial.bytes(), None, &mut meter())
        .unwrap();
    let mut group = bench.benchmark_group("gts_v2_state_repeated");
    let mut comparison = None;
    for method in [Method::Full, Method::Establish, Method::Reuse] {
        let mut file = Memory {
            bytes: initial.bytes().to_vec(),
            trusted: base.head(),
            read: 0,
            written: 0,
            barriers: 0,
            version: (method != Method::Full).then_some(0),
        };
        let mut session = Session::new(1 << 24);
        let update = |file: &mut Memory, session: &mut Session| {
            if method == Method::Establish {
                session.discard();
            }
            let expected = file.trusted.generation;
            let next_generation = expected.checked_add(1).unwrap().to_le_bytes();
            let mut invocation = [0; 32];
            invocation[..8].copy_from_slice(&next_generation);
            let request = Request {
                release: pins.release,
                definition: pins.definition,
                expected,
                invocation,
                actor: [2; 32],
                audience: [3; 32],
                action: Action::Changes(&[Change {
                    field: 1,
                    index: if pages > 31 { 248 } else { 8 },
                    value: Some(&next_generation),
                }]),
            };
            let mut cost = meter();
            let result = session
                .transact(
                    &release,
                    file,
                    &request,
                    Mode::Submit,
                    Protection::Clear,
                    &mut cost,
                )
                .unwrap();
            file.trusted = result.head;
            cost.charges()
        };
        update(&mut file, &mut session);
        let before = (file.read, file.written);
        let window = CurrentThreadWindow::open();
        let charged = update(&mut file, &mut session);
        let allocations = window.close();
        let traffic = session.traffic();
        assert_eq!(traffic.method, method);
        assert_eq!(traffic.read, (file.read - before.0) as u64);
        assert_eq!(traffic.written, (file.written - before.1) as u64);
        assert_eq!(
            file.bytes,
            *comparison.get_or_insert_with(|| file.bytes.clone())
        );
        println!(
            "pages={pages} simulated_storage=memory traffic={traffic:?} allocation={allocations} charges={charged:?}"
        );
        group.bench_function(BenchmarkId::new(format!("{method:?}"), pages), |b| {
            b.iter(|| black_box(update(&mut file, &mut session)));
        });
    }
    group.finish();
}

fn state(bench: &mut Bench) {
    for pages in [4, 65] {
        repeated(bench, pages);
    }
    for page in [16, 64, 256] {
        for packed in [false, true] {
            measure(bench, page, packed);
        }
    }
}

bench_group!(benches, state);
bench_main!(benches);
