// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Replay a public registry 3 publication over loopback HTTP.
//! Run from a source checkout with `cargo run --locked -p purrdf-validate --example gts_snapshot_http`.
//! Only the public fixture may prefix the embedded artifact.

use purrdf_gts::cose::SigningKeyRef;
use purrdf_gts::fixture::{fixed_composite_key, visible_snapshot_projection};
use purrdf_gts::nested::GTS_MEDIA_TYPE;
use purrdf_gts::v2::snapshot::native::{
    NativeAnswerGrade, NativeGraphScope, NativeManifest, NativePacking, NativePattern, QuadOrder,
    ShardBound, ShardInput, ShardSetIdentity,
    compound::{Limits, Scan},
};
use purrdf_gts::v2::snapshot::{
    AcceptedSnapshot, AuthorityFrame, BootstrapRead, Derivation, DerivationGrant, DerivationScope,
    HttpObject, HttpRangeRequest, HttpRangeResponse, HttpRead, HttpSnapshot, ProjectionVariant,
    SelectedSnapshot, SnapshotBinding, SnapshotBounds, SnapshotError, SnapshotLocation,
    SnapshotOffer, SnapshotProjection, SnapshotReader, SnapshotSelection, SnapshotSelector,
    SnapshotTraffic, SnapshotWriter, check_derivation,
};
use purrdf_gts::v2::{CompositeSigning, Header, HeldKey, Item, SignatureInputs};
use purrdf_hash::hex;
use purrdf_rdf::gts::{ShardArchive, ShardFile, ShardQueryLimits, dataset_from_gts_v2_fold};
use purrdf_sparql_eval::{NativeSparqlEngine, QueryOptions};
use purrdf_validate::shard_query::{ShardPlan, ShardResult};
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::process::Command;
use std::time::Duration;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const STATE: &str = "e1ee70b3e4998803c4da4c160166ea2863247382c3044283822de594ccd494a5";
const PIN: &str = "c4658f4342b3f9a5cce130cf5029243e05f4457e2fd581b62cf64ffdb02afcfe";
const DATASET: &str = "eced74c6dc666e94bd25ed060c0e85cf168e5bd9b849b3a33b09a18d8f54abcc";
const MANIFEST: &str = "a5d927ed93eeea5ac28979c48eae15251037197d082507b44f5a53d85c3f37cc";
const CATALOG: &str = "21948af19cd6cbe8648f6bbd8d5454c1ccb25f9d2cacec75ae1fcca27bd193a5";
const LEAF: &str = "ddf601226c90ba6e5ba8e2c7e59bc4ff70a7440b2352aab705281700de7d0117";
const TERMS: &str = "4cababe67729b55a7f3a6afe04e97db61b2e15a4adcaf51e0f457886bfad7fda";
const MEMBER_READS: [(u64, u64, &str); 5] = [
    (1800, 11, "locator"),
    (1462, 338, PIN),
    (615, 383, MANIFEST),
    (11, 159, TERMS),
    (255, 90, LEAF),
];
const LIMITS: ShardQueryLimits = ShardQueryLimits {
    transport: SnapshotBounds {
        blocks: 128,
        requests: 128,
        physical: 65536,
        decoded: 65536,
        per_request: 4096,
        range_output: 4096,
        per_frame: 4096,
        per_encoded_frame: 4096,
    },
    rows: 8,
    workspace: 1 << 20,
};
const TIMEOUT: Duration = Duration::from_secs(10);
const BOUNDS: SnapshotBounds = SnapshotBounds {
    blocks: 16,
    requests: 16,
    physical: 4096,
    decoded: 4096,
    per_request: 512,
    range_output: 512,
    per_frame: 512,
    per_encoded_frame: 512,
};

// The registry 3 publication has one public source segment followed by
// the relocatable standalone layout and its own state-bound catalog.
fn fixture() -> io::Result<(Vec<u8>, Vec<u8>)> {
    let mut source = std::fs::read(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../gts/tests/golden/snapshot/publication.bin"),
    )?;
    assert_eq!(source.len(), 2197);
    let publication = source.split_off(386);
    Ok((source, publication))
}

fn publish(source: &SnapshotProjection) -> Result<Vec<u8>> {
    let (file, pin) = source.standalone(
        NativePacking {
            inline: false,
            ..NativePacking::default()
        },
        &[],
        4096,
        4096,
    )?;
    assert_eq!(hex::encode(&pin), PIN);
    Ok(file)
}

fn expected_snapshot() -> Result<SelectedSnapshot<'static>> {
    Ok(SelectedSnapshot {
        scope: DerivationScope {
            history: [77; 32],
            projection: ProjectionVariant::Visible,
            layout_revision: 1,
            families: &[0, 1, 2, 3, 4, 5],
        },
        state: hex::decode_32_canonical(STATE).ok_or("invalid state digest")?,
        manifest: hex::decode_32_canonical(MANIFEST).ok_or("invalid manifest digest")?,
        dataset: hex::decode_32_canonical(DATASET).ok_or("invalid dataset digest")?,
        quad_count: 1,
    })
}

struct Assertion {
    public_key: String,
    authority: String,
    set: Vec<u8>,
    receipt: Vec<u8>,
    identity: ShardSetIdentity,
}

// Export only the public example and its independently reconstructed
// inputs. A real deployment authenticates approval.json out of band.
fn export(dir: &Path, file: &[u8], assertion: &Assertion) -> Result<()> {
    use purrdf_lex::json::{Value, write_compact};
    let identity = assertion.identity;
    let approval = Value::object([
        ("history", Value::from(hex::encode(&identity.history))),
        ("publication", hex::encode(&identity.publication).into()),
        ("state", hex::encode(&identity.state).into()),
        ("dataset", hex::encode(&identity.dataset).into()),
        ("manifest", hex::encode(&identity.manifest).into()),
        ("projection", "visible".into()),
        (
            "receipt_sha256",
            hex::encode(&purrdf_hash::sha2::Sha256::digest(&assertion.receipt)).into(),
        ),
    ]);
    std::fs::create_dir(dir)?;
    std::fs::write(dir.join("member.gts"), file)?;
    std::fs::write(dir.join("set.gts"), &assertion.set)?;
    std::fs::write(dir.join("receipt.bin"), &assertion.receipt)?;
    std::fs::write(dir.join("approval.json"), write_compact(&approval))?;
    println!(
        "public member publication={PIN} length={} etag=\"{}\"",
        file.len(),
        hex::encode(purrdf_hash::blake3::hash(file).as_bytes())
    );
    Ok(())
}

struct TrustedReceipt([u8; 32]);
impl purrdf_core::SegmentedReceiptAuthority for TrustedReceipt {
    fn authenticate(&self, receipt: &[u8]) -> std::result::Result<(), purrdf_core::SegmentedError> {
        if purrdf_hash::blake3::hash(receipt).as_bytes() == &self.0 {
            Ok(())
        } else {
            Err(purrdf_core::SegmentedError::SnapshotMismatch)
        }
    }
}

fn reopen(inputs: &[String]) -> Result<ShardArchive> {
    let [
        publication,
        manifest,
        authority,
        encoded_receipt,
        encoded_set,
    ] = inputs
    else {
        return Err("expected authorized set and receipt".into());
    };
    let digest = |s: &str| hex::decode_32_canonical(s).ok_or("invalid digest");
    let expected = ShardSetIdentity {
        history: [77; 32],
        state: digest(STATE)?,
        dataset: digest(DATASET)?,
        variant: ProjectionVariant::Visible,
        publication: digest(publication)?,
        manifest: digest(manifest)?,
    };
    let archive = ShardArchive::reopen(
        hex::decode_canonical(encoded_set)?,
        expected,
        &hex::decode_canonical(encoded_receipt)?,
        &TrustedReceipt(digest(authority)?),
        65536,
        LIMITS.transport,
    )?;
    let traffic = SnapshotTraffic {
        blocks: 2,
        requests: 4,
        physical: 1040,
        decoded: 659,
        verified_frames: 3,
    };
    if archive.certification_traffic() != traffic {
        return Err("unexpected read counts while reopening the public set".into());
    }
    println!("reopened strict set traffic={traffic:?}");
    Ok(archive)
}

// The publisher reconstructs every permutation. The fixture key is public
// test material and must never be trusted outside this demonstration.
fn attest(source: &SnapshotProjection, original: &[u8], reference: &[u8]) -> Result<Assertion> {
    let mut reader = SnapshotReader::new(
        reference.len() as u64,
        BOUNDS,
        |start: u64, buf: &mut [u8]| {
            let first = usize::try_from(start).map_err(io::Error::other)?;
            buf.copy_from_slice(&reference[first..first + buf.len()]);
            Ok(Some(buf.len()))
        },
    );
    let catalog = reader.open(
        BootstrapRead::Exact,
        Some(hex::decode_32_canonical(PIN).ok_or("invalid pin digest")?),
    )?;
    assert_eq!(hex::encode(&catalog.directory().digest), CATALOG);
    let selection = reader
        .select(&catalog, None)?
        .ok_or("missing reference selection")?;
    let manifest = NativeManifest::open(&selection)?;
    let expected = expected_snapshot()?;
    let rebuilt = manifest.reconstruct(&mut reader, expected, source)?;
    let trust = check_derivation(
        expected,
        Some(selection.manifest().payload()),
        4096,
        None,
        &SignatureInputs::default(),
        &[],
        Some(&rebuilt),
    )?;
    println!("local reconstruction {expected:?}");
    let Derivation::Rebuilt(proof) = trust.derivation else {
        return Err("reference layout contradicts its source".into());
    };
    let key = fixed_composite_key(41);
    let mut writer = SnapshotWriter::new(Vec::new(), 0, 4096)?;
    let location = writer.append_derivation_with_mode(
        &proof,
        SigningKeyRef::Composite(&key),
        CompositeSigning::Deterministic,
    )?;
    let bytes = writer.into_inner();
    let end = usize::try_from(location.start + location.encoded)?;
    let (archive, set) = certify_set(source, &selection, original.to_vec(), reference.to_vec())?;
    Ok(Assertion {
        set,
        receipt: archive.receipt(4096)?,
        identity: archive.identity(),
        public_key: hex::encode(&key.verifying_key().to_bytes()),
        authority: hex::encode(&bytes[..end]),
    })
}

// Read the detached signed frame under the independently granted public
// test key. The recipient needs neither source bytes nor local index pages.
fn delegated(
    selection: &SnapshotSelection,
    public_key: &str,
    authority: &str,
) -> Result<AcceptedSnapshot<'static>> {
    let mut public = [0; purrdf_gts::cose::composite::PUBLIC_KEY_LENGTH];
    if hex::decode_canonical_to_slice(public_key, &mut public)? != public.len()
        || authority.len() > 2 * (8192 + 11)
    {
        return Err("invalid test authority input".into());
    }
    let key = HeldKey::composite(&public);
    let signer = key.key_id;
    let keys = SignatureInputs::try_new(vec![signer], vec![key])?;
    let bytes = hex::decode_canonical(authority)?;
    let item = Item::first(&bytes)?.ok_or("missing authority opener")?;
    let header = Header::decode(item)?;
    let opener = header.identifier().ok_or("unidentified authority opener")?;
    let proof = AuthorityFrame {
        registry: header.registry_version(),
        opener,
        predecessor: opener,
        bytes: &bytes[item.bytes().len()..],
    };
    let expected = expected_snapshot()?;
    let check = |grants: &[DerivationGrant<'_>]| {
        check_derivation(
            expected,
            Some(selection.manifest().payload()),
            4096,
            Some(proof),
            &keys,
            grants,
            None,
        )
    };
    assert!(check(&[])?.accepted().is_none());
    let accepted = check(&[DerivationGrant {
        signer,
        scope: expected.scope,
    }])?
    .accepted()
    .ok_or("missing public derivation authority")?;
    assert_eq!(accepted.signer(), Some(&signer));
    println!(
        "delegated authority={} bytes={} selection={expected:?}",
        hex::encode(&signer),
        proof.bytes.len()
    );
    Ok(accepted)
}

// Bind the public object as the only member of a locally certified set.
// Keep the set dictionary and proof and release every local member byte.
fn certify_set(
    source: &SnapshotProjection,
    selected: &SnapshotSelection,
    original: Vec<u8>,
    reference: Vec<u8>,
) -> Result<(ShardArchive, Vec<u8>)> {
    let mut writer = SnapshotWriter::new(Vec::new(), 0, 4096)?;
    let manifest = writer.write_shard_set(
        source,
        QuadOrder::Spog,
        &[ShardInput {
            source,
            selected,
            upper: ShardBound::End,
            blank_map: &[],
        }],
        NativePacking::default(),
    )?;
    let state = *source.state();
    let (bytes, publication) = writer.publish(&[SnapshotOffer {
        binding: SnapshotBinding {
            variant: source.variant(),
            state,
            manifest,
            authority: None,
        },
        dataset: *source.dataset_digest(),
        position: (0, 1),
    }])?;
    let pin = selected.publication();
    let mut archive = ShardArchive::certify(
        [77; 32],
        source.variant(),
        ShardFile {
            publication,
            state,
            bytes: bytes.clone(),
            source: original.clone(),
        },
        vec![ShardFile {
            publication: pin,
            state,
            bytes: reference,
            source: original,
        }],
        &[],
        purrdf_gts::v2::ReadLimits::default(),
        LIMITS.transport,
    )?;
    let traffic = SnapshotTraffic {
        blocks: 12,
        requests: 16,
        physical: 2861,
        decoded: 1463,
        verified_frames: 14,
    };
    if archive.certification_traffic() != traffic {
        return Err("unexpected read counts while certifying the public set".into());
    }
    println!("certified set traffic={traffic:?}");
    assert!(archive.release_member(&pin));
    Ok((archive, bytes))
}

fn header(stream: &mut TcpStream) -> io::Result<String> {
    stream.set_read_timeout(Some(TIMEOUT))?;
    let mut bytes = Vec::new();
    while !bytes.ends_with(b"\r\n\r\n") {
        if bytes.len() >= 4096 {
            return Err(io::Error::other("oversize HTTP header"));
        }
        let mut byte = [0];
        stream.read_exact(&mut byte)?;
        bytes.push(byte[0]);
    }
    String::from_utf8(bytes).map_err(io::Error::other)
}

struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    stream: TcpStream,
}
impl Read for Reply {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.stream.read(buf)
    }
}
impl HttpRangeResponse for Reply {
    fn status(&self) -> u16 {
        self.status
    }
    fn headers(&self) -> impl Iterator<Item = (&[u8], &[u8])> {
        self.headers
            .iter()
            .map(|(name, value)| (name.as_bytes(), value.as_bytes()))
    }
}

fn send(address: SocketAddr, request: HttpRangeRequest<'_>) -> io::Result<Reply> {
    let mut stream = TcpStream::connect_timeout(&address, TIMEOUT)?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    let tag = str::from_utf8(request.if_match).map_err(io::Error::other)?;
    write!(
        stream,
        "GET /public.gts HTTP/1.1\r\nHost: {address}\r\nRange: bytes={}-{}\r\nIf-Match: {tag}\r\nAccept-Encoding: identity\r\nConnection: close\r\n\r\n",
        request.first, request.last
    )?;
    let text = header(&mut stream)?;
    let mut lines = text.lines();
    let status = lines
        .next()
        .and_then(|line| line.split_ascii_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| io::Error::other("invalid HTTP status"))?;
    let mut headers = Vec::new();
    for line in lines.filter(|line| !line.is_empty()) {
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| io::Error::other("invalid HTTP field"))?;
        headers.push((name.to_owned(), value.trim().to_owned()));
    }
    Ok(Reply {
        status,
        headers,
        stream,
    })
}

fn query(
    address: SocketAddr,
    extent: u64,
    tag: &str,
    case: &str,
    public_key: &str,
    authority: &str,
    inputs: &[String],
) -> Result<()> {
    if !address.ip().is_loopback()
        || !matches!(extent, 1811 | 2197)
        || !matches!(
            case,
            "hit" | "absent" | "withheld" | "revoked" | "changed" | "stale"
        )
    {
        return Err("expected a public snapshot replay on loopback".into());
    }

    let mut reader = HttpSnapshot::reader(extent, tag.as_bytes(), BOUNDS, |request| {
        send(address, request)
    })?;
    let catalog = reader.open(
        BootstrapRead::Exact,
        Some(hex::decode_32_canonical(PIN).ok_or("invalid pin digest")?),
    )?;
    let selector = SnapshotSelector::State(
        ProjectionVariant::Visible,
        hex::decode_32_canonical(STATE).ok_or("invalid state digest")?,
    );
    let selected = reader
        .select(&catalog, Some(selector))?
        .ok_or("selected state unavailable")?;
    let native = NativeManifest::open(&selected)?;
    let accepted = delegated(&selected, public_key, authority)?;
    let object = if case == "hit" { 1 } else { 2 };
    let pattern = NativePattern {
        slots: [3, 2, object].map(std::num::NonZeroU64::new),
        graph: NativeGraphScope::Default,
    };
    let answer = native.scan(&mut reader, &accepted, QuadOrder::Spog, pattern, 1);
    println!(
        "case={case} state={STATE} projection=visible audience=public graph=default publication={PIN} manifest={MANIFEST} selection={:?} directory={:?} pattern={pattern:?} answer={answer:?} traffic={:?}",
        selected.binding(),
        catalog.directory(),
        reader.traffic()
    );
    assert_eq!(reader.traffic().requests, 5);
    if matches!(case, "changed" | "stale") {
        assert!(matches!(answer, Err(SnapshotError::Identity)));
        return Ok(());
    }
    let result = answer?;
    let leaf = SnapshotLocation {
        start: extent - 1811 + 255,
        encoded: 90,
        decoded: 11,
        digest: hex::decode_32_canonical(LEAF).ok_or("invalid leaf digest")?,
    };
    if matches!(case, "withheld" | "revoked") {
        assert_eq!(result.grade, NativeAnswerGrade::Incomplete);
        assert_eq!(result.rows, [] as [[u64; 4]; 0]);
        assert_eq!(result.evidence.missing.len(), 1);
        assert_eq!(result.evidence.missing[0].location, leaf);
        assert!(!result.evidence.missing[0].capacity);
        if case == "revoked" {
            return Ok(());
        }
    } else {
        assert_eq!(
            result.evidence.verified,
            [
                hex::decode_32_canonical(MANIFEST).ok_or("invalid manifest digest")?,
                leaf.digest
            ]
        );
        if case == "hit" {
            assert_eq!(result.grade, NativeAnswerGrade::Exact);
            assert_eq!(result.rows, [[3, 2, 1, 0]]);
        } else {
            assert_eq!(result.grade, NativeAnswerGrade::Absent);
            assert_eq!(result.rows, [] as [[u64; 4]; 0]);
        }
    }
    // The parent independently pins the strict reconstruction. This
    // process has only the public set, receipt and range URL.
    let archive = reopen(inputs)?;
    sparql(&archive, address, extent, tag, case, leaf)
}

fn ask(case: &str) -> String {
    let object = if case == "hit" { "a" } else { "p" };
    format!("PREFIX e: <https://example.org/> ASK {{ e:z e:p e:{object} }}")
}

fn sparql(
    archive: &ShardArchive,
    address: SocketAddr,
    extent: u64,
    tag: &str,
    case: &str,
    leaf: SnapshotLocation,
) -> Result<()> {
    let pin = hex::decode_32_canonical(PIN).ok_or("invalid pin digest")?;
    let view = archive.view_with_members(LIMITS, None, move |member| {
        if member.publication != pin {
            return Err(SnapshotError::Selector);
        }
        HttpSnapshot::bind(extent, tag.as_bytes(), move |request| {
            send(address, request)
        })
        .map(Some)
    })?;
    let text = ask(case);
    let plan = ShardPlan::prepare(&text)?;
    let answer = plan.evaluate(
        &view,
        Limits {
            rows: 8,
            scans: 1,
            pairs: 0,
        },
    )?;
    println!("SPARQL {text} case={case} {answer:?}");
    let [Scan::Shards(scan)] = answer.solutions.scans() else {
        return Err("expected one shard scan".into());
    };
    if case == "withheld" {
        assert!(matches!(answer.result, ShardResult::Ask(None)));
        let [gap] = scan.missing.as_slice() else {
            return Err("expected one incomplete interval".into());
        };
        assert_eq!(gap.interval.lower, ShardBound::First);
        assert_eq!(gap.interval.upper, ShardBound::End);
        assert_eq!(gap.publication, Some(pin));
        assert_eq!(gap.block, Some(leaf));
        assert!(!gap.capacity);
    } else {
        assert!(scan.missing.is_empty());
        assert!(matches!(answer.result,ShardResult::Ask(Some((truth,_))) if truth==(case=="hit")));
    }
    let mut reads = answer
        .solutions
        .reads()
        .iter()
        .filter(|r| r.publication == pin);
    for (start, length, digest) in MEMBER_READS {
        let read = reads.next().ok_or("missing member read")?;
        assert_eq!(
            (read.start, read.length, read.requests),
            (start + extent - 1811, length, 1)
        );
        let served = case != "withheld" || digest != LEAF;
        assert_eq!(read.served, served);
        if matches!(digest, MANIFEST | TERMS | LEAF) {
            assert_eq!(
                read.expected.map(|b| b.digest),
                hex::decode_32_canonical(digest)
            );
            assert_eq!(read.verified, served);
        }
    }
    assert!(reads.next().is_none());
    Ok(())
}

fn serve(
    mut stream: TcpStream,
    object: &HttpObject<'_>,
    case: &str,
    expected: (u64, u64, &str),
    site: Option<SocketAddr>,
) -> Result<()> {
    stream.set_write_timeout(Some(TIMEOUT))?;
    let request = header(&mut stream)?;
    let mut lines = request.lines();
    let authorized = lines.next() == Some("GET /public.gts HTTP/1.1");
    let mut read = HttpRead::default();
    let mut identity = false;
    for line in lines.filter(|line| !line.is_empty()) {
        let (name, value) = line.split_once(": ").ok_or("malformed request field")?;
        match name {
            "Range" if read.range.is_none() => read.range = Some(value),
            "If-Match" if read.if_match.is_none() => read.if_match = Some(value),
            "Accept-Encoding" => identity = value == "identity",
            "Host" | "Connection" => {}
            _ => return Err("unexpected request field".into()),
        }
    }
    let (start, length, pin) = expected;
    let wanted = format!("bytes={start}-{}", start + length - 1);
    if !authorized || !identity || read.range != Some(wanted.as_str()) {
        return Err("unexpected range request".into());
    }
    let withheld = case == "withheld" && pin == LEAF;
    let revoked = case == "revoked" && pin == LEAF;
    let reply = object.reply(read, if withheld { 0 } else { 512 }, |audience| {
        authorized && audience == "public" && !revoked
    });
    if revoked {
        assert_eq!(
            (
                reply.status,
                reply.etag,
                reply.content_range,
                reply.length,
                reply.body.len()
            ),
            (404, None, None, 0, 0)
        );
        stream.write_all(b"HTTP/1.1 404 Reply\r\nCache-Control: private, no-store\r\nConnection: close\r\nContent-Length: 0\r\n\r\n")?;
        println!("GET /public.gts {wanted} status=404 etag=none body=0 revoked");
        return Ok(());
    }
    let tag = reply.etag.ok_or("expected public representation")?;
    if read.if_match != Some(tag) {
        return Err("missing representation pin".into());
    }
    assert_eq!(reply.status, if withheld { 503 } else { 206 });
    if let Some(address) = site {
        let path = format!("/published/{}.gts", tag.trim_matches('"'));
        let mut origin = TcpStream::connect_timeout(&address, TIMEOUT)?;
        write!(
            origin,
            "GET {path} HTTP/1.1\r\nHost: a.example\r\nRange: {wanted}\r\nIf-Match: {tag}\r\nAccept-Encoding: identity\r\nConnection: close\r\n\r\n"
        )?;
        let fields = header(&mut origin)?;
        let mut body = Vec::new();
        origin.take(513).read_to_end(&mut body)?;
        println!(
            "GET {path} {wanted} if-match={tag} {fields}bytes={} withheld={withheld}",
            body.len()
        );
        assert!(fields.starts_with("HTTP/1.1 206 "));
        assert!(fields.contains(&format!("ETag: {tag}\r\n")));
        assert_eq!(body.len() as u64, length);
        if !withheld {
            assert_eq!(body, reply.body);
            stream.write_all(fields.as_bytes())?;
            stream.write_all(&body)?;
            return Ok(());
        }
    }
    let tag = if pin == LEAF && matches!(case, "changed" | "stale") {
        "\"changed\""
    } else {
        tag
    };
    let body = if pin == LEAF && case == "stale" {
        &[0_u8; 90][..]
    } else {
        reply.body
    };
    let mut response = format!(
        "HTTP/1.1 {} Reply\r\nConnection: close\r\nContent-Type: {GTS_MEDIA_TYPE}\r\nAccept-Ranges: bytes\r\nCache-Control: no-store\r\nETag: {tag}\r\nContent-Length: {}\r\n",
        reply.status, reply.length
    );
    if let Some(range) = reply.content_range {
        use std::fmt::Write as _;
        write!(response, "Content-Range: {range}\r\n")?;
    }
    response.push_str("\r\n");
    let mut wire = response.into_bytes();
    wire.extend_from_slice(body);
    stream.write_all(&wire)?;
    println!(
        "GET /public.gts {wanted} if-match={} status={} etag={tag} body={} expected={pin}",
        read.if_match.ok_or("missing If-Match")?,
        reply.status,
        body.len()
    );
    Ok(())
}

fn replay(file: &[u8], case: &str, assertion: &Assertion, site: Option<SocketAddr>) -> Result<()> {
    let object = HttpObject::new(file, "public");
    let metadata = object.reply(
        HttpRead {
            head: true,
            ..HttpRead::default()
        },
        0,
        |audience| audience == "public",
    );
    let tag = metadata.etag.ok_or("missing entity tag")?;
    let base = metadata.length as u64 - 1811;
    let ranges = [
        (1800, 11, "locator"),
        (1462, 338, PIN),
        (1009, 453, CATALOG),
        (615, 383, MANIFEST),
        (255, 90, LEAF),
    ];
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let address = listener.local_addr()?;
    let executable = std::env::current_exe()?;
    std::thread::scope(|scope| -> Result<()> {
        let child = scope.spawn(move || -> io::Result<_> {
            let status = Command::new(executable)
                .arg("read")
                .arg(address.to_string())
                .arg(metadata.length.to_string())
                .arg(tag)
                .arg(case)
                .arg(&assertion.public_key)
                .arg(&assertion.authority)
                .arg(hex::encode(&assertion.identity.publication))
                .arg(hex::encode(&assertion.identity.manifest))
                .arg(hex::encode(
                    purrdf_hash::blake3::hash(&assertion.receipt).as_bytes(),
                ))
                .arg(hex::encode(&assertion.receipt))
                .arg(hex::encode(&assertion.set))
                .status();
            // Wake accept even when the child exits before its final request.
            TcpStream::connect_timeout(&address, TIMEOUT)?;
            status
        });
        let additional = MEMBER_READS
            .into_iter()
            .filter(|_| !matches!(case, "changed" | "stale" | "revoked"));
        for (start, length, pin) in ranges.into_iter().chain(additional) {
            let (stream, _) = listener.accept()?;
            serve(stream, &object, case, (start + base, length, pin), site)?;
        }
        if !child.join().map_err(|_| "reader thread failed")??.success() {
            return Err("reader process failed".into());
        }
        Ok(())
    })
}

fn main() -> Result<()> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    if let [
        command,
        address,
        extent,
        tag,
        case,
        public_key,
        authority,
        inputs @ ..,
    ] = args.as_slice()
        && command == "read"
    {
        return query(
            address.parse()?,
            extent.parse()?,
            tag,
            case,
            public_key,
            authority,
            inputs,
        );
    }
    let (site, output) = match args.as_slice() {
        [] => (None, None),
        [flag, dir] if flag == "export" => (None, Some(Path::new(dir))),
        [flag, address] if flag == "site" && address.parse::<SocketAddr>()?.ip().is_loopback() => {
            (Some(address.parse()?), None)
        }
        _ => {
            return Err(
                "expected no arguments, export <new-directory> or site <loopback-address>".into(),
            );
        }
    };
    let (source, reference) = fixture()?;
    let projection = visible_snapshot_projection(&source, STATE);
    let dataset = dataset_from_gts_v2_fold(projection.import())?;
    let engine = NativeSparqlEngine::new();
    for (case, expected) in [("hit", true), ("absent", false)] {
        let query = ask(case);
        let plan = engine.prepare_query(&query, None)?;
        let answer = engine.query_prepared(&dataset, &plan, &[], &QueryOptions::EMPTY)?;
        println!("oracle {query} => {answer:?}");
        assert!(matches!(answer,purrdf_core::SparqlResult::Boolean(value) if value==expected));
    }
    let file = publish(&projection)?;
    assert_eq!(file, reference);
    if site.is_some() {
        let assertion = attest(&projection, &source, &file)?;
        for case in ["hit", "absent", "withheld"] {
            replay(&file, case, &assertion, site)?;
        }
        return Ok(());
    }
    let embedded = [source.as_slice(), file.as_slice()].concat();
    if let Some(dir) = output {
        export(dir, &file, &attest(&projection, &source, &file)?)?;
        return export(
            &dir.join("embedded"),
            &embedded,
            &attest(&projection, &source, &embedded)?,
        );
    }
    for bytes in [&file, &embedded] {
        let assertion = attest(&projection, &source, bytes)?;
        for case in ["hit", "absent", "withheld", "revoked", "changed", "stale"] {
            println!("extent={} case={case}", bytes.len());
            replay(bytes, case, &assertion, None)?;
        }
    }
    Ok(())
}
