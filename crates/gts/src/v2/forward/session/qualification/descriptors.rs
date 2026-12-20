// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P10 physical catalog observations from authenticated role-2 frames.

use super::{Json, array, digest, fs, key_id, text, uint};
use crate::v2::{
    FrameField, Item, ReadCapacity, ReadGraph, read,
    snapshot::{
        BootstrapRead, CatalogCertificate, CatalogProblem, DescriptorEntry, DescriptorLimits,
        ProjectionVariant, SnapshotBinding, SnapshotBounds, SnapshotCatalog, SnapshotError,
        SnapshotLocation, SnapshotOffer, SnapshotRangeInput, SnapshotReader, SnapshotSelection,
        SnapshotWriter,
    },
};
use purrdf_lex::cbor::head;
use std::cell::Cell;
use std::path::Path;

pub(super) const ENTRY: &str = "P10/snapshot-descriptors/physical/cases.json";

const SOURCE: &str = "e8ad330592f8044c0d4fd7901efa79c90853881fb265ab8fae0730b93308cd59";

const LIMITS: DescriptorLimits = DescriptorLimits {
    primaries: 64,
    matches: 64,
};

pub(super) const BOUNDS: SnapshotBounds = SnapshotBounds {
    blocks: 64,
    requests: 64,
    physical: 262_144,
    decoded: 262_144,
    per_request: 4096,
    range_output: 4096,
    per_encoded_frame: 4096,
    per_frame: 4096,
};

struct Segment {
    bytes: Vec<u8>,
    catalog: SnapshotCatalog,
    first_leaf: u64,
    root: u64,
    label: Option<u64>,
}

impl Segment {
    // These are immutable layout segments, without a publication suffix.
    // Authenticate the file, locate the manifest and close a private copy
    // for ordinary selection. The measured requests start at the manifest.
    fn open(root: &Path, file: &str) -> Self {
        let path = format!("P10/snapshot-descriptors/physical/{file}");
        let sums = fs::read_to_string(root.join("SHA256SUMS")).unwrap();
        let hash = sums
            .lines()
            .find_map(|line| {
                let (hash, name) = line.split_once("  ")?;
                (name == path).then_some(hash)
            })
            .unwrap();
        let data = fs::read(root.join(path)).unwrap();
        assert_eq!(digest(&data), hash);
        let ReadGraph::Second(graph) = read(&data, ReadCapacity::default()).unwrap() else {
            panic!("generation 2")
        };
        graph.require_current_registry().unwrap();
        assert!(graph.frame_failures.is_empty());
        assert!(graph.framing_tail.is_none());
        let mut at = Item::first(&data).unwrap().unwrap().bytes().len();
        let mut catalog = Vec::new();
        let mut label = None;
        let mut manifest = None;
        while at < data.len() {
            let item = Item::first(&data[at..]).unwrap().unwrap();
            let frame = item.frame().unwrap().unwrap();
            let bytes = head::read_bytes(&mut frame.field(FrameField::Payload)).unwrap();
            let mut f = crate::v2::fields::Fields::new(bytes);
            f.record(2).unwrap();
            assert_eq!(f.uint().unwrap(), 2);
            f.array().unwrap();
            match f.uint().unwrap() {
                0 => {
                    assert_eq!(f.uint().unwrap(), 1);
                    let dataset = *f.fixed_bytes::<32>().unwrap();
                    let digest =
                        head::read_bytes(&mut frame.field(FrameField::PayloadDigest)).unwrap();
                    manifest = Some((
                        dataset,
                        SnapshotLocation {
                            start: at as u64,
                            encoded: item.bytes().len() as u64,
                            decoded: bytes.len() as u64,
                            digest: digest.try_into().unwrap(),
                        },
                    ));
                }
                1 => label = Some(at as u64),
                2 => {}
                4 => catalog.push(at as u64),
                _ => panic!("unexpected physical catalog block"),
            }
            at += item.bytes().len();
        }
        let (dataset, manifest) = manifest.unwrap();
        let writer = SnapshotWriter::new(data, at as u64, 4096).unwrap();
        let (bytes, pin) = writer
            .publish(&[SnapshotOffer {
                binding: SnapshotBinding {
                    state: purrdf_hash::hex::decode_32(SOURCE).unwrap(),
                    variant: ProjectionVariant::Visible,
                    manifest,
                    authority: None,
                },
                dataset,
                position: (0, 2),
            }])
            .unwrap();
        let mut reader =
            SnapshotReader::new(bytes.len() as u64, BOUNDS, |at: u64, out: &mut [u8]| {
                Ok(Some(read_at(&bytes, at, out)))
            });
        let publication = reader.open(BootstrapRead::Exact, Some(pin)).unwrap();
        Self {
            bytes,
            catalog: publication,
            first_leaf: catalog[0],
            root: *catalog.last().unwrap(),
            label,
        }
    }

    fn reader<'a>(
        &'a self,
        denied: Option<u64>,
        limit: u64,
        attempts: &'a Cell<u64>,
    ) -> SnapshotReader<impl SnapshotRangeInput + 'a> {
        SnapshotReader::new(
            self.bytes.len() as u64,
            SnapshotBounds {
                requests: limit,
                ..BOUNDS
            },
            move |at: u64, out: &mut [u8]| {
                if denied == Some(at) {
                    attempts.set(attempts.get() + 1);
                    return Ok(None);
                }
                Ok(Some(read_at(&self.bytes, at, out)))
            },
        )
    }

    fn certify(&self, class: u8) -> CatalogCertificate {
        let attempts = Cell::new(0);
        let mut reader = self.reader(None, BOUNDS.requests, &attempts);
        let selected = reader.select(&self.catalog, None).unwrap().unwrap();
        selected
            .required_descriptors(&mut reader, class, LIMITS, None)
            .unwrap()
            .certificate
            .unwrap()
    }
}

fn read_at(bytes: &[u8], at: u64, out: &mut [u8]) -> usize {
    let start = usize::try_from(at).unwrap();
    out.copy_from_slice(&bytes[start..start + out.len()]);
    out.len()
}

fn lookup<R: SnapshotRangeInput>(
    selected: &SnapshotSelection,
    reader: &mut SnapshotReader<R>,
    kind: u8,
    revision: u8,
) -> Result<Option<DescriptorEntry>, SnapshotError> {
    let entry = selected.lookup_descriptor(reader, kind, revision)?;
    if let Some(entry) = entry {
        let payload = entry.descriptor.read_payload(reader).inspect_err(|error| {
            if let SnapshotError::DescriptorWithheld(loc) = error {
                assert_eq!(loc, &entry.descriptor.payload);
            }
        })?;
        let mut f = crate::v2::fields::Fields::new(payload.body());
        f.array()?;
        assert_eq!(f.uint()?, u64::from(kind));
        assert_eq!(f.uint()?, u64::from(revision));
    }
    Ok(entry)
}

fn core_rows<R: SnapshotRangeInput>(
    selected: &SnapshotSelection,
    reader: &mut SnapshotReader<R>,
) -> usize {
    use crate::v2::snapshot::{
        DerivationScope, SelectedSnapshot, check_derivation,
        native::{NativeAnswerGrade, NativeManifest, NativePattern, QuadOrder},
    };
    let source = crate::fixture::visible_snapshot_projection(
        include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/golden/snapshot/tiny-source.bin"
        )),
        SOURCE,
    );
    let manifest = NativeManifest::open(selected).unwrap();
    let scope = SelectedSnapshot {
        scope: DerivationScope {
            history: [77; 32],
            projection: source.variant(),
            layout_revision: 1,
            families: &[0, 1, 2, 3, 4, 5],
        },
        state: *source.state(),
        manifest: selected.binding().manifest.digest,
        dataset: *source.dataset_digest(),
        quad_count: source.quad_count() as u64,
    };
    let rebuilt = manifest.reconstruct(reader, scope, &source).unwrap();
    let evidence = check_derivation(
        scope,
        Some(selected.manifest().payload()),
        4096,
        None,
        &crate::v2::SignatureInputs::default(),
        &[],
        Some(&rebuilt),
    )
    .unwrap();
    let accepted = evidence.accepted().unwrap();
    let inventory = manifest
        .dictionary(&accepted)
        .unwrap()
        .graph_inventory(reader, None, 4)
        .unwrap();
    assert_eq!(inventory.grade, NativeAnswerGrade::Exact);
    assert!(matches!(inventory.rows.as_slice(), [(_, 0)]));
    let result = manifest
        .scan(
            reader,
            &accepted,
            QuadOrder::Spog,
            NativePattern::default(),
            4,
        )
        .unwrap();
    assert_eq!(result.grade, NativeAnswerGrade::Exact);
    assert_eq!(result.rows.len(), source.quad_count());
    result.rows.len() + inventory.rows.len()
}

fn variant(binding: &Json) -> ProjectionVariant {
    match uint(&binding["variant"]) {
        1 => ProjectionVariant::Visible,
        2 => ProjectionVariant::Whole,
        other => panic!("projection {other}"),
    }
}

// The detached assertion cases supply the two logical bindings separately
// from the physical segments. The segments supply manifest and payload pins.
fn covered(
    root: &Path,
    authority: &Json,
    binding: &Json,
    selected: &SnapshotSelection,
    entry: DescriptorEntry,
) -> bool {
    let other = Segment::open(root, text(&authority["segment"]));
    let attempts = Cell::new(0);
    let mut reader = other.reader(None, BOUNDS.requests, &attempts);
    let other = reader.select(&other.catalog, None).unwrap().unwrap();
    let descriptor = lookup(&other, &mut reader, 1, 1)
        .unwrap()
        .unwrap()
        .descriptor;
    let asserted = &authority["binding"];
    let scope = crate::v2::snapshot::DescriptorScope {
        state: key_id(&asserted["source"]),
        variant: variant(asserted),
        audience: uint(&asserted["audience"]),
        dataset: key_id(&asserted["dataset"]),
        manifest: other.binding().manifest.digest,
        payload: authority
            .get("payload")
            .map_or(descriptor.payload.digest, key_id),
        kind: authority.get("kind").map_or(descriptor.kind, byte),
        revision: authority.get("revision").map_or(descriptor.revision, byte),
        coverage: descriptor.coverage,
    };
    scope.covers(
        SnapshotBinding {
            state: key_id(&binding["source"]),
            variant: variant(binding),
            ..selected.binding()
        },
        key_id(&binding["dataset"]),
        uint(&binding["audience"]),
        entry.descriptor,
    )
}

fn byte(value: &Json) -> u8 {
    u8::try_from(uint(value)).unwrap()
}

fn failure(problem: CatalogProblem) -> &'static str {
    match problem {
        CatalogProblem::Mask => "catalog mask",
        CatalogProblem::Projection => "catalog projection",
        CatalogProblem::Key | CatalogProblem::Order => "catalog key",
        CatalogProblem::Classes | CatalogProblem::Children => {
            panic!("unexpected catalog defect {problem:?}")
        }
        CatalogProblem::Fence => "catalog fence",
        CatalogProblem::Identity => "catalog identity",
    }
}

#[derive(Default)]
struct Observation {
    matches: usize,
    outcome: &'static str,
    failure: Option<&'static str>,
    finding: Option<&'static str>,
    used: bool,
    honest: Option<u64>,
}

impl Observation {
    fn record(&mut self, result: Result<usize, SnapshotError>) {
        self.outcome = match result {
            Ok(0) => "absent",
            Ok(count) => {
                self.matches = count;
                "exact"
            }
            Err(SnapshotError::Catalog(problem)) => {
                self.failure = Some(failure(problem));
                "failed"
            }
            Err(SnapshotError::DescriptorCapacity(_)) => {
                self.finding = Some("certification");
                "incomplete"
            }
            Err(SnapshotError::DescriptorWithheld(_)) => {
                self.finding = Some("withheld");
                "incomplete"
            }
            Err(error) => panic!("unexpected catalog error {error}"),
        }
    }
}

fn discover<R: SnapshotRangeInput>(
    root: &Path,
    case: &Json,
    segment: &Segment,
    selected: &SnapshotSelection,
    reader: &mut SnapshotReader<R>,
    out: &mut Observation,
) {
    let Some(served) = case.get("served") else {
        // A certification operation asks whether the catalog verifies,
        // independently of whether a particular class has any entries.
        out.record(
            selected
                .required_descriptors(reader, 1, LIMITS, None)
                .map(|result| usize::from(result.certificate.is_some())),
        );
        return;
    };
    let class = byte(served);
    let certificate = if let Some(file) = case.get("certificate_segment") {
        let certificate = Segment::open(root, text(file)).certify(class);
        let honest = Segment::open(root, text(&case["honest_segment"]));
        let attempts = Cell::new(0);
        let mut control = honest.reader(None, BOUNDS.requests, &attempts);
        let candidate = control.select(&honest.catalog, None).unwrap().unwrap();
        let result = candidate
            .required_descriptors(
                &mut control,
                byte(&case["honest_served"]),
                LIMITS,
                Some(&certificate),
            )
            .unwrap();
        assert_eq!(result.descriptors, []);
        out.honest = Some(control.traffic().requests);
        Some(certificate)
    } else if text(&case["name"]).ends_with("-with-certificate") {
        Some(segment.certify(class))
    } else {
        None
    };
    out.record(
        selected
            .required_descriptors(reader, class, LIMITS, certificate.as_ref())
            .map(|d| d.descriptors.len()),
    );
}

pub(super) fn observe(root: &Path, job: &Json, case: &Json, suite: &str, measured: &str) -> Json {
    assert_eq!(text(&job["access"]), "operation");
    let segment = Segment::open(root, text(&case["segment"]));
    let attempts = Cell::new(0);
    let limit = case.get("request_limit").map_or(BOUNDS.requests, uint);
    let denied = case.get("withheld").map(|v| match text(v) {
        "catalog" => segment.root,
        "page" | "leaf of the key" => segment.first_leaf,
        "payload" => segment.label.expect("withheld label descriptor"),
        what => panic!("unexpected withheld {what}"),
    });
    let mut reader = segment.reader(denied, limit, &attempts);
    let selected = reader.select(&segment.catalog, None).unwrap().unwrap();
    if let Some(key) = case.get("key")
        && case.get("served").is_some()
    {
        // The accelerator and required invocations have separate traffic.
        let key = array(key);
        let hits = Cell::new(0);
        let mut advisory = segment.reader(denied, limit, &hits);
        let binding = advisory.select(&segment.catalog, None).unwrap().unwrap();
        assert!(matches!(
            lookup(&binding, &mut advisory, byte(&key[1]), byte(&key[2])),
            Err(SnapshotError::DescriptorWithheld(loc)) if Some(loc.start) == denied
        ));
        assert_eq!(hits.get(), 1);
        assert_eq!(core_rows(&binding, &mut advisory), 2);
    }
    let mut out = Observation::default();
    if let Some(key) = case.get("key")
        && case.get("served").is_none()
    {
        let key = array(key);
        assert_eq!(uint(&key[0]), 1);
        let result = lookup(&selected, &mut reader, byte(&key[1]), byte(&key[2]));
        if let Some(at) = denied {
            assert!(
                matches!(&result, Err(SnapshotError::DescriptorWithheld(loc)) if loc.start == at)
            );
        }
        out.record(result.map(|entry| usize::from(entry.is_some())));
    } else if let Some(authority) = case.get("authority") {
        let entry = lookup(&selected, &mut reader, 1, 1).unwrap().unwrap();
        out.used = covered(root, authority, &case["binding"], &selected, entry);
        out.finding = (!out.used).then_some("unverified");
        out.record(Ok(core_rows(&selected, &mut reader)));
    } else if let Some(family) = case.get("family") {
        assert_eq!(uint(family), 1);
        out.record(Ok(core_rows(&selected, &mut reader)));
    } else {
        discover(root, case, &segment, &selected, &mut reader, &mut out);
    }
    let mut fields = vec![
        ("id", job["id"].clone()),
        ("suite_sha256", Json::from(suite)),
        ("input_sha256", Json::from(measured)),
    ];
    for requested in array(&job["fields"]) {
        let key = text(requested);
        let value = match key {
            "outcome" => Json::from(out.outcome),
            "served" | "honest_served" => case[key].clone(),
            "requests" => Json::from(reader.traffic().requests),
            "withheld_attempts" => Json::from(attempts.get()),
            "honest_requests" => Json::from(out.honest.unwrap()),
            "failure" => Json::from(out.failure.unwrap()),
            "finding" => Json::from(out.finding.unwrap()),
            "findings" => Json::array(out.finding.into_iter().map(Json::from)),
            "used" => Json::array(out.used.then_some(Json::from("D1"))),
            "matches" => Json::from(out.matches as u64),
            "prefix_scan_rows" => {
                let control_attempts = Cell::new(0);
                let mut control = segment.reader(None, BOUNDS.requests, &control_attempts);
                let (_, catalog) = selected.descriptor_catalog().unwrap();
                let count =
                    crate::v2::snapshot::prefix_count(&mut control, catalog, byte(&case["served"]))
                        .unwrap();
                Json::from(count as u64)
            }
            other => panic!("unexpected physical field {other}"),
        };
        fields.push((key, value));
    }
    Json::object(fields)
}
