// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Integration test for per-frame provenance on the streaming read path
//! (`purrdf_gts::reader::{FrameContext, StreamingSink::frame}`).
//!
//! Cross-checks the streaming `FrameContext` events fired by
//! [`read_to_sink`] against the offline `replication::inventory` view of the
//! same bytes: both derive their per-frame `(content-id, byte range, wire
//! type, valid)` from the same frames, so they must agree field-for-field.

#[path = "support/tail_drain_failure.rs"]
mod tail_drain_failure;

use purrdf_gts::dictionary::{DictionaryError, TermKey, TermLease, TermStorage};
use purrdf_gts::model::{AnnotationRow, ByteRange, OpaqueNode, Quad, ReifierRow, Term};
use purrdf_gts::reader::{FrameContext, GtsReadLimits, StreamingSink, read_to_sink};
use purrdf_gts::reader::{
    ReadOptions, read_to_sink_from_reader_with_dictionary_and_limits, read_to_sink_with_dictionary,
    read_to_sink_with_dictionary_and_limits,
};
use purrdf_gts::replication::inventory;
use purrdf_gts::writer::Writer;
use purrdf_lex::allocation::{Ceiling, Memory, OwnedAdmission, SharedOwned};
use std::sync::Arc;
use tail_drain_failure::TailDrainFailureReader;

/// Owned copy of one streamed [`FrameContext`], captured for later assertion.
struct CapturedFrame {
    segment_index: u64,
    frame_index: u64,
    content_id: Vec<u8>,
    start: u64,
    end: u64,
    frame_type: String,
    valid: bool,
}

/// A [`StreamingSink`] that records every [`FrameContext`] it receives, in
/// arrival order, and nothing else.
#[derive(Default)]
struct CapturingSink {
    frames: Vec<CapturedFrame>,
}

impl StreamingSink for CapturingSink {
    fn frame(&mut self, ctx: FrameContext<'_>) {
        self.frames.push(CapturedFrame {
            segment_index: ctx.segment_index,
            frame_index: ctx.frame_index,
            content_id: ctx.content_id.to_vec(),
            start: ctx.range.start,
            end: ctx.range.end,
            frame_type: ctx.frame_type.to_string(),
            valid: ctx.valid,
        });
    }
}

/// A 2-segment fixture: two `Writer::new("generic")` blob-writer outputs
/// concatenated, mirroring the fixture in `replication.rs`'s own tests.
fn two_segment_fixture() -> Vec<u8> {
    let mut first = Writer::new("generic");
    first.add_blob(b"a", None, None);
    first.add_blob(b"b", None, None);
    let mut data = first.to_bytes();

    let mut second = Writer::new("generic");
    second.add_blob(b"c", None, None);
    data.extend_from_slice(&second.to_bytes());
    data
}

#[test]
fn streaming_frame_provenance_matches_offline_inventory() {
    let data = two_segment_fixture();

    let mut sink = CapturingSink::default();
    let result = read_to_sink(&data, true, None, &mut sink);
    assert!(result.diagnostics.is_empty(), "fixture must fold cleanly");

    let inv = inventory(&data);
    assert!(!inv.has_problems(), "fixture must inventory cleanly");

    let expected_total: usize = inv.segments.iter().map(|s| s.frames.len()).sum();
    assert_eq!(sink.frames.len(), expected_total);

    // Captured frames arrive in file order, one-to-one with the inventory's
    // segment/frame ordering.
    let mut captured = sink.frames.iter();
    for segment in &inv.segments {
        for frame in &segment.frames {
            let ctx = captured
                .next()
                .expect("streaming sink under-reported frames");
            assert_eq!(ctx.segment_index, segment.index);
            assert_eq!(ctx.frame_index, frame.frame_index);
            assert_eq!(ctx.content_id, frame.id);
            assert_eq!(ctx.start, frame.start);
            assert_eq!(ctx.end, frame.end);
            assert_eq!(ctx.frame_type, frame.frame_type);
            assert_eq!(ctx.valid, frame.valid);
        }
    }
    assert!(
        captured.next().is_none(),
        "streaming sink over-reported frames"
    );

    // Every valid frame's provenance is independently re-verifiable against
    // the source bytes.
    for ctx in &sink.frames {
        if ctx.valid {
            let recomputed = FrameContext {
                segment_index: ctx.segment_index,
                frame_index: ctx.frame_index,
                content_id: &ctx.content_id,
                range: ByteRange {
                    start: ctx.start,
                    end: ctx.end,
                },
                frame_type: &ctx.frame_type,
                valid: ctx.valid,
            };
            assert!(
                recomputed.verify(&data),
                "valid frame at segment {} frame {} should verify",
                ctx.segment_index,
                ctx.frame_index
            );
        }
    }
}

// -- frame-before-rows ordering ----------------------------------------------

/// A [`StreamingSink`] that records every event — `frame()` and every row
/// callback — into ONE interleaved log, tagging each entry so the test can
/// tell frame markers from row events.
#[derive(Default)]
struct OrderingSink {
    log: Vec<String>,
    leases: Vec<TermLease>,
    refuse_scratch: bool,
    replay_scratch: bool,
    scratch_opened: usize,
    fail_first_scratch: bool,
    scratch_fault: Option<&'static str>,
    diagnostics: Vec<purrdf_gts::model::Diagnostic>,
    refuse_in_frame: Option<(&'static str, Arc<std::sync::atomic::AtomicBool>)>,
}

#[derive(Default)]
struct LocalReplay(std::io::Cursor<Vec<u8>>);

/// Replay storage whose one named operation fails.
struct FaultyReplay {
    inner: LocalReplay,
    fault: &'static str,
}
impl FaultyReplay {
    fn check(&self, operation: &str) -> std::io::Result<()> {
        if self.fault == operation {
            Err(std::io::Error::other(format!("{operation} fault")))
        } else {
            Ok(())
        }
    }
}
impl std::io::Read for FaultyReplay {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        self.check("read")?;
        self.inner.read(bytes)
    }
}
impl std::io::Write for FaultyReplay {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.check("write")?;
        if self.fault == "zero-write" {
            return Ok(0);
        }
        self.inner.write(bytes)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.check("flush")?;
        self.inner.flush()
    }
}
impl std::io::Seek for FaultyReplay {
    fn seek(&mut self, position: std::io::SeekFrom) -> std::io::Result<u64> {
        self.check("seek")?;
        self.inner.seek(position)
    }
}
impl purrdf_lex::cbor::ReplayStorage for FaultyReplay {
    fn finish(&mut self) -> std::io::Result<()> {
        self.check("finish")?;
        Ok(())
    }
}
impl std::io::Read for LocalReplay {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        std::io::Read::read(&mut self.0, bytes)
    }
}
impl std::io::Write for LocalReplay {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        std::io::Write::write(&mut self.0, bytes)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
impl std::io::Seek for LocalReplay {
    fn seek(&mut self, position: std::io::SeekFrom) -> std::io::Result<u64> {
        std::io::Seek::seek(&mut self.0, position)
    }
}
impl purrdf_lex::cbor::ReplayStorage for LocalReplay {
    fn finish(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl OrderingSink {
    fn record_term(&mut self, segment: u64, term: usize) {
        self.log.push(format!("term:{segment}:{term}"));
    }
}

impl StreamingSink for OrderingSink {
    fn frame_scratch(
        &mut self,
    ) -> Option<std::io::Result<Box<dyn purrdf_lex::cbor::ReplayStorage>>> {
        if self.replay_scratch {
            self.scratch_opened += 1;
            if let Some(fault) = self.scratch_fault {
                return Some(Ok(Box::new(FaultyReplay {
                    inner: LocalReplay::default(),
                    fault,
                })));
            }
            if self.fail_first_scratch && self.scratch_opened == 1 {
                return Some(Err(std::io::Error::other("transient scratch failure")));
            }
            return Some(Ok(Box::new(LocalReplay::default())));
        }
        self.refuse_scratch.then(|| {
            Err(purrdf_hash::error::io_error(
                std::io::ErrorKind::Other,
                purrdf_testkit::error_capture::CallerRefusal { limit: u128::MAX },
            ))
        })
    }
    fn frame(&mut self, ctx: FrameContext<'_>) {
        if let Some((kind, flag)) = &self.refuse_in_frame
            && ctx.frame_type == *kind
        {
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        self.log
            .push(format!("frame:{}:{}", ctx.segment_index, ctx.frame_index));
    }
    fn term(&mut self, segment_index: u64, term_id: usize, _term: Arc<Term>) {
        self.record_term(segment_index, term_id);
    }
    fn stored_term(
        &mut self,
        segment: u64,
        id: usize,
        term: TermLease,
    ) -> Result<(), DictionaryError> {
        self.record_term(segment, id);
        self.leases.push(term);
        Ok(())
    }
    fn quad(&mut self, segment_index: u64, _quad: Quad) {
        self.log.push(format!("quad:{segment_index}"));
    }
    fn reifier(&mut self, segment_index: u64, _reifier: ReifierRow) {
        self.log.push(format!("reifier:{segment_index}"));
    }
    fn annotation(&mut self, segment_index: u64, _annotation: AnnotationRow) {
        self.log.push(format!("annotation:{segment_index}"));
    }
    fn blob(&mut self, segment_index: u64, _digest: &str, _meta: Option<&purrdf_lex::cbor::Value>) {
        self.log.push(format!("blob:{segment_index}"));
    }
    fn opaque(&mut self, segment_index: u64, _opaque: &OpaqueNode) {
        self.log.push(format!("opaque:{segment_index}"));
    }
    fn diagnostic(&mut self, diagnostic: &purrdf_gts::model::Diagnostic) {
        self.diagnostics.push(diagnostic.clone());
    }
    fn suppression(&mut self, segment_index: u64, suppression: &purrdf_gts::model::Suppression) {
        self.log.push(format!(
            "suppression:{segment_index}:{}:{:?}:{:?}",
            suppression.targets.len(),
            suppression.reason,
            suppression.by
        ));
    }
}

struct TermAccount {
    dropped: Arc<std::sync::atomic::AtomicUsize>,
    account: OwnedAdmission<Ceiling>,
}

impl Drop for TermAccount {
    fn drop(&mut self) {
        self.dropped
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

#[derive(Default)]
struct StoredTerms {
    terms: std::collections::BTreeMap<TermKey, TermLease>,
    bindings: std::collections::BTreeMap<TermKey, purrdf_gts::model::Triple3>,
    dropped: Arc<std::sync::atomic::AtomicUsize>,
    fail_read: bool,
    refuse_reads: Option<Arc<std::sync::atomic::AtomicBool>>,
    refused_reads: usize,
    omit_read: bool,
    metadata: purrdf_gts::dictionary::ReaderMetadata,
    metadata_calls: usize,
    refuse_metadata: bool,
    epoch: Option<Arc<std::sync::atomic::AtomicU64>>,
    advance_epoch: Option<Arc<std::sync::atomic::AtomicBool>>,
    bind_refusal: Option<&'static str>,
    encoded_frame_limit: Option<usize>,
    commits: usize,
}

impl TermStorage for StoredTerms {
    fn reader_metadata(
        &mut self,
        usage: purrdf_gts::dictionary::ReaderMetadata,
    ) -> Result<(), DictionaryError> {
        self.metadata_calls += 1;
        if self.refuse_metadata {
            return Err(DictionaryError::Corrupt("original metadata refusal"));
        }
        self.metadata = usage;
        Ok(())
    }
    fn limits(&mut self) -> Result<purrdf_gts::dictionary::DictionaryLimits, DictionaryError> {
        Ok(purrdf_gts::dictionary::DictionaryLimits {
            encoded_frame_bytes: self.encoded_frame_limit.unwrap_or(4096),
            decoded_frame_bytes: 4096,
            metadata_entries: 4096,
        })
    }
    fn put(&mut self, key: TermKey, term: &Term) -> Result<(), DictionaryError> {
        let mut owner = TermAccount {
            dropped: Arc::clone(&self.dropped),
            account: OwnedAdmission::new(Ceiling(4096)),
        };
        let mut memory = Memory::new(&mut owner.account);
        let copied = Term {
            kind: term.kind,
            value: term
                .value
                .as_deref()
                .map(|text| memory.string(text))
                .transpose()?,
            datatype: term.datatype,
            lang: term
                .lang
                .as_deref()
                .map(|text| memory.string(text))
                .transpose()?,
            direction: term
                .direction
                .as_deref()
                .map(|text| memory.string(text))
                .transpose()?,
            reifier: term.reifier,
            triple: term.triple,
        };
        memory.add_bytes(SharedOwned::<Term>::allocation_layout::<TermAccount>().size())?;
        self.terms
            .insert(key, TermLease::try_from_admitted(copied, owner)?);
        Ok(())
    }

    fn get(&mut self, key: TermKey) -> Result<Option<TermLease>, DictionaryError> {
        if self.fail_read
            || self
                .refuse_reads
                .as_ref()
                .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::SeqCst))
        {
            self.refused_reads += 1;
            return Err(purrdf_hash::error::io_error(
                std::io::ErrorKind::Other,
                purrdf_testkit::error_capture::CallerRefusal { limit: u128::MAX },
            )
            .into());
        }
        Ok((!self.omit_read)
            .then(|| self.terms.get(&key).cloned())
            .flatten())
    }

    fn checkpoint(&mut self, _units: u64) -> Result<(), DictionaryError> {
        if self
            .advance_epoch
            .as_ref()
            .is_some_and(|advance| advance.swap(false, std::sync::atomic::Ordering::SeqCst))
        {
            let epoch = self
                .epoch
                .as_ref()
                .ok_or(DictionaryError::Corrupt("checkpoint epoch owner is absent"))?;
            epoch.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        Ok(())
    }
    fn commit(&mut self) -> Result<(), DictionaryError> {
        self.commits += 1;
        Ok(())
    }

    fn first_binding(
        &mut self,
        key: TermKey,
    ) -> Result<Option<purrdf_gts::model::Triple3>, DictionaryError> {
        Ok(self.bindings.get(&key).copied())
    }

    fn bind_first(
        &mut self,
        key: TermKey,
        triple: purrdf_gts::model::Triple3,
    ) -> Result<(), DictionaryError> {
        if let Some(cause) = self.bind_refusal {
            return Err(DictionaryError::Corrupt(cause));
        }
        self.bindings.entry(key).or_insert(triple);
        Ok(())
    }
}

#[derive(Default)]
struct StopOnceAfterStoredTerm {
    stop_once: std::cell::Cell<bool>,
    terms: usize,
}

impl StreamingSink for StopOnceAfterStoredTerm {
    fn continue_reading(&self) -> bool {
        !self.stop_once.replace(false)
    }

    fn stored_term(
        &mut self,
        _segment: u64,
        _id: usize,
        _term: TermLease,
    ) -> Result<(), DictionaryError> {
        self.terms += 1;
        self.stop_once.set(true);
        Ok(())
    }
}

#[test]
fn transient_cancellation_is_latched_before_metadata_and_commit() {
    let mut writer = Writer::new("generic");
    writer.add_terms(&[Term::iri("https://example.org/term")]);
    let bytes = writer.into_bytes();

    let mut cancelled_storage = StoredTerms::default();
    let mut cancelled_sink = StopOnceAfterStoredTerm::default();
    read_to_sink_with_dictionary_and_limits(
        &bytes,
        ReadOptions::default(),
        GtsReadLimits::UNBOUNDED,
        &mut cancelled_storage,
        &mut cancelled_sink,
    )
    .expect("consumer cancellation remains a non-error stop");
    assert_eq!(cancelled_sink.terms, 1);
    assert_eq!(cancelled_storage.metadata_calls, 0);
    assert_eq!(cancelled_storage.commits, 0);

    let mut accepted_storage = StoredTerms::default();
    read_to_sink_with_dictionary_and_limits(
        &bytes,
        ReadOptions::default(),
        GtsReadLimits::UNBOUNDED,
        &mut accepted_storage,
        &mut OrderingSink::default(),
    )
    .expect("a clean accepted read commits once");
    assert_eq!(accepted_storage.commits, 1);
}

#[test]
fn stored_reifier_is_delivered_only_after_binding_admission() {
    let mut writer = Writer::new("generic");
    writer.add_terms(&[
        Term::iri("https://example.org/s"),
        Term::iri("https://example.org/p"),
        Term::literal("value", None),
    ]);
    writer.add_reifies(&[(0, (0, 1, 2), None)]);
    let mut storage = StoredTerms {
        bind_refusal: Some("original reifier binding refusal"),
        ..StoredTerms::default()
    };
    let mut sink = OrderingSink::default();
    read_to_sink_with_dictionary(
        &writer.into_bytes(),
        ReadOptions::default(),
        &mut storage,
        &mut sink,
    )
    .expect_err("the original binding refusal aborts the stored read");
    assert!(!sink.log.iter().any(|event| event.starts_with("reifier:")));
    assert_eq!(storage.commits, 0);
}

#[test]
fn final_limit_refusal_never_commits_dictionary_storage() {
    let bytes = three_frame_fixture();
    let mut storage = StoredTerms::default();
    let mut limits = GtsReadLimits::UNBOUNDED;
    limits.diagnostics = 0;
    read_to_sink_with_dictionary_and_limits(
        &bytes,
        ReadOptions::new(false, Some(&[0; 32])),
        limits,
        &mut storage,
        &mut OrderingSink::default(),
    )
    .expect_err("the expected-head diagnostic exceeds the final callback contract");
    assert_eq!(storage.commits, 0);

    read_to_sink_with_dictionary_and_limits(
        &bytes,
        ReadOptions::default(),
        GtsReadLimits::UNBOUNDED,
        &mut storage,
        &mut OrderingSink::default(),
    )
    .expect("the matching neighbor commits");
    assert_eq!(storage.commits, 1);
}

#[test]
fn bounded_dictionary_tail_admission_precedes_commit() {
    let first = three_frame_fixture();
    let second_header = Writer::new("generic").into_bytes();
    let mut second = Writer::new("generic");
    second.add_terms(&[Term::iri(format!(
        "https://example.org/{}",
        "x".repeat(8192)
    ))]);
    let mut prefix = first.clone();
    prefix.extend(second_header);
    let mut complete = first;
    complete.extend(second.into_bytes());
    let options = ReadOptions::new(false, None);

    let mut refused = StoredTerms::default();
    let mut input_limited = GtsReadLimits::UNBOUNDED;
    input_limited.encoded_input_bytes = prefix.len();
    let error = read_to_sink_from_reader_with_dictionary_and_limits(
        std::io::Cursor::new(&complete),
        options,
        input_limited,
        &mut refused,
        &mut OrderingSink::default(),
    )
    .expect_err("the unread segment tail exceeds the complete input contract");
    assert!(matches!(
        error,
        DictionaryError::Limit {
            resource: "encoded-input-bytes",
            ..
        }
    ));
    assert_eq!(refused.commits, 0);

    let (items, torn) = purrdf_gts::wire::iter_items(&complete);
    assert!(torn.is_none());
    let tail_frame_bytes = complete.len() - items.last().expect("the tail frame exists").0;
    let mut frame_refused = StoredTerms {
        encoded_frame_limit: Some(tail_frame_bytes - 1),
        ..StoredTerms::default()
    };
    let error = read_to_sink_from_reader_with_dictionary_and_limits(
        std::io::Cursor::new(&complete),
        options,
        GtsReadLimits::UNBOUNDED,
        &mut frame_refused,
        &mut OrderingSink::default(),
    )
    .expect_err("the oversized tail frame is a typed dictionary refusal");
    assert!(matches!(
        error,
        DictionaryError::Limit {
            resource: "encoded-frame-bytes",
            required,
            limit,
        } if required == tail_frame_bytes && limit == tail_frame_bytes - 1
    ));
    assert_eq!(frame_refused.commits, 0);

    let mut exact = StoredTerms {
        encoded_frame_limit: Some(tail_frame_bytes),
        ..StoredTerms::default()
    };
    let mut exact_limits = GtsReadLimits::UNBOUNDED;
    exact_limits.encoded_input_bytes = complete.len();
    read_to_sink_from_reader_with_dictionary_and_limits(
        std::io::Cursor::new(&complete),
        options,
        exact_limits,
        &mut exact,
        &mut OrderingSink::default(),
    )
    .expect("the exact complete tail boundary commits once");
    assert_eq!(exact.commits, 1);

    let mut malformed = prefix.clone();
    malformed.push(0xff);
    let mut failed = StoredTerms::default();
    let error = read_to_sink_from_reader_with_dictionary_and_limits(
        TailDrainFailureReader::new(malformed, prefix.len(), "distinct dictionary drain failure"),
        options,
        GtsReadLimits::UNBOUNDED,
        &mut failed,
        &mut OrderingSink::default(),
    )
    .expect_err("the item and drain failures remain typed together");
    let DictionaryError::Tail { torn, drain } = error else {
        panic!("expected combined dictionary tail failure");
    };
    assert_eq!(torn.offset, prefix.len() as u64);
    assert!(
        drain
            .to_string()
            .contains("distinct dictionary drain failure")
    );
    assert_eq!(failed.commits, 0);
}

type IndexedIdentity = Box<
    dyn FnMut(
        &std::io::Cursor<Vec<u8>>,
    ) -> std::io::Result<purrdf_gts::reader::indexed::AccessBinding>,
>;
type IndexedTestDictionary<'a> = purrdf_gts::reader::indexed::IndexedDictionary<
    std::io::Cursor<Vec<u8>>,
    IndexedIdentity,
    &'a mut StoredTerms,
>;
fn indexed_dictionary(bytes: Vec<u8>, storage: &mut StoredTerms) -> IndexedTestDictionary<'_> {
    use purrdf_gts::reader::indexed::{
        AccessBinding, AccessOwner, DecodeCapabilities, IndexedCatalog, IndexedDictionary,
        IndexedInput, LookupPolicy,
    };
    let capabilities = DecodeCapabilities::new(Arc::new(|_: &str| None));
    let limits = storage.limits().expect("host limits");
    let epoch = storage.epoch.clone();
    let policy = Arc::new(LookupPolicy {
        allow_segments: true,
        expected_head: None,
        limits,
    });
    let binding = AccessBinding {
        source: AccessOwner::from_owner(Arc::new(())),
        generation: 0,
        length: bytes.len() as u64,
        capabilities: capabilities.owner().clone(),
        capability_generation: 0,
        policy: policy.owner(),
    };
    let current: IndexedIdentity = Box::new(move |_| {
        let mut current = binding.clone();
        if let Some(epoch) = &epoch {
            current.generation = epoch.load(std::sync::atomic::Ordering::SeqCst);
        }
        Ok(current)
    });
    let input =
        IndexedInput::new(std::io::Cursor::new(bytes), current, limits).expect("bound input");
    let catalog =
        IndexedCatalog::new(input, capabilities, policy).expect("concrete decoder and policy");
    IndexedDictionary::new(catalog, storage).expect("matching host admission")
}

#[test]
fn indexed_raw_terms_match_full_reader_and_preserve_warm_diagnostics_and_pins() {
    let mut writer = Writer::new("rdf12");
    writer.add_terms(&[Term::iri("urn:first")]);
    let snapshot = purrdf_lex::cbor::Value::Map(vec![(
        "terms".into(),
        purrdf_lex::cbor::Value::Array(vec![
            purrdf_gts::writer::term_to_wire(&Term::iri("urn:datatype")),
            purrdf_lex::cbor::Value::Map(vec![
                ("k".into(), 1.into()),
                ("v".into(), "value".into()),
                ("dt".into(), 0.into()),
                ("l".into(), "invalid_tag".into()),
            ]),
        ]),
    )]);
    writer.add_frame("snapshot", Some(snapshot), None, None, None);
    writer.add_index();
    writer.add_terms(&[Term::iri("urn:tail")]);
    let bytes = writer.into_bytes();
    let expected = purrdf_gts::reader::read(&bytes, false, None);
    assert_eq!(expected.diagnostics.len(), 1);
    let mut storage = StoredTerms::default();
    let dropped = Arc::clone(&storage.dropped);
    let mut indexed = indexed_dictionary(bytes, &mut storage);
    assert_eq!(indexed.work().read_bytes, 0, "opening performs no scan");
    let key = TermKey {
        segment: 0,
        term: 2,
    };
    let selected = indexed.get(key).expect("selected snapshot block");
    assert_eq!(*selected.term, expected.terms[2]);
    assert_eq!(selected.diagnostics, expected.diagnostics);
    let cold = indexed.work();
    let cold_retained = selected.term.retained_bytes();
    let warm = indexed.get(key).expect("warm admitted descriptor");
    assert_eq!(*warm.term, *selected.term);
    assert_eq!(warm.diagnostics, selected.diagnostics);
    assert_eq!(
        indexed.work().read_bytes,
        cold.read_bytes,
        "warm lookup performs no source read"
    );
    let warm_retained = warm.term.retained_bytes();
    assert!(cold_retained > 0);
    assert_eq!(
        warm_retained, cold_retained,
        "warm lease pins the same admitted owner"
    );
    eprintln!(
        "selected shared raw owner: cold work {cold:?}, retained bytes {cold_retained}; warm work {:?}, retained bytes {warm_retained} (same owner, not additive)",
        indexed.work()
    );
    for (term, expected) in expected.terms.iter().enumerate() {
        assert_eq!(
            *indexed
                .get(TermKey { segment: 0, term })
                .expect("full-reader raw parity")
                .term,
            *expected
        );
    }
    assert!(indexed.metadata().entries > indexed.metadata().frame_ids);
    drop(indexed);
    assert_eq!(storage.terms.len(), 4);
    assert!(storage.metadata.entries > storage.metadata.frame_ids);
    drop(storage);
    assert_eq!(
        dropped.load(std::sync::atomic::Ordering::SeqCst),
        3,
        "escaped selected owner stays pinned"
    );
    drop(selected);
    assert_eq!(dropped.load(std::sync::atomic::Ordering::SeqCst), 3);
    drop(warm);
    assert_eq!(dropped.load(std::sync::atomic::Ordering::SeqCst), 4);
}

#[test]
fn indexed_raw_lookup_rejects_unproven_bindings_and_original_metadata_refusal() {
    use purrdf_gts::reader::indexed::IndexedError;
    let term = Term::iri("urn:original");
    let key = TermKey {
        segment: 0,
        term: 0,
    };
    let mut writer = Writer::new("rdf12");
    writer.add_terms(std::slice::from_ref(&term));
    writer.add_index();
    let bytes = writer.into_bytes();
    let mut storage = StoredTerms::default();
    storage.put(key, &term).expect("unproven prepopulation");
    storage
        .bind_first(key, (0, 0, 0))
        .expect("unproven future binding");
    let mut indexed = indexed_dictionary(bytes.clone(), &mut storage);
    assert!(matches!(
        indexed.get(key),
        Err(IndexedError::Dictionary(DictionaryError::Corrupt(
            "new source term already has a stored first binding"
        )))
    ));
    drop(indexed);
    let mut storage = StoredTerms {
        refuse_metadata: true,
        ..StoredTerms::default()
    };
    let mut indexed = indexed_dictionary(bytes, &mut storage);
    for _ in 0..2 {
        assert!(matches!(
            indexed.get(key),
            Err(IndexedError::Dictionary(DictionaryError::Corrupt(
                "original metadata refusal"
            )))
        ));
    }
    drop(indexed);
    assert!(
        storage.terms.is_empty(),
        "metadata refusal cannot publish a partial dictionary"
    );
}

#[test]
fn indexed_binding_preserves_source_order_late_ambiguity_and_warm_bound_terms() {
    let mut writer = Writer::new("rdf12");
    writer.add_terms(&[
        Term::iri("urn:s"),
        Term::iri("urn:p"),
        Term::iri("urn:o"),
        Term::iri("urn:r"),
    ]);
    writer.add_reifies(&[(3, (0, 1, 2), None), (3, (0, 1, 0), None)]);
    writer.add_terms(&[Term {
        kind: purrdf_gts::model::TermKind::Triple,
        value: None,
        datatype: None,
        lang: None,
        direction: None,
        reifier: Some(3),
        triple: None,
    }]);
    writer.add_index();
    let bytes = writer.into_bytes();
    let expected = purrdf_gts::reader::read(&bytes, false, None);
    let advance = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut storage = StoredTerms {
        epoch: Some(Arc::new(std::sync::atomic::AtomicU64::new(0))),
        advance_epoch: Some(Arc::clone(&advance)),
        ..StoredTerms::default()
    };
    let key = TermKey {
        segment: 0,
        term: 3,
    };
    let mut indexed = indexed_dictionary(bytes, &mut storage);
    indexed
        .prepare_reference_access(0)
        .expect("explicit authenticated reference preparation");
    let selected = indexed.first_binding(key).expect("source-ordered binding");
    assert_eq!(selected.triple, expected.reifier(3));
    assert_eq!(selected.diagnostics, expected.diagnostics);
    assert_eq!(selected.diagnostics[0].code, "ConflictingReifier");
    let cold = indexed.work().read_bytes;
    let warm = indexed
        .first_binding(key)
        .expect("warm already-bound original term");
    assert_eq!(warm.triple, selected.triple);
    assert_eq!(warm.diagnostics, selected.diagnostics);
    assert_eq!(indexed.work().read_bytes, cold);
    advance.store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(
        matches!(
            indexed.prepare_reference_access(0),
            Err(purrdf_gts::reader::indexed::IndexedError::BindingChanged(_))
        ),
        "cached preparation must check source again after the host checkpoint"
    );
    drop(indexed);
    assert_eq!(
        storage.terms.len(),
        4,
        "late anchor metadata must not admit its unrelated descriptor"
    );
}

#[test]
fn indexed_binding_uses_original_recursive_row_refusal_before_accepting_a_neighbor() {
    let mut writer = Writer::new("rdf12");
    writer.add_terms(&[
        Term::iri("urn:s"),
        Term::iri("urn:p"),
        Term::iri("urn:o"),
        Term::iri("urn:r"),
        Term {
            kind: purrdf_gts::model::TermKind::Triple,
            value: None,
            datatype: None,
            lang: None,
            direction: None,
            reifier: Some(3),
            triple: None,
        },
    ]);
    writer.add_reifies(&[(3, (4, 1, 2), None), (3, (0, 1, 2), None)]);
    writer.add_index();
    let bytes = writer.into_bytes();
    let expected = purrdf_gts::reader::read(&bytes, false, None);
    let mut storage = StoredTerms::default();
    let mut indexed = indexed_dictionary(bytes, &mut storage);
    indexed
        .prepare_reference_access(0)
        .expect("explicit authenticated reference preparation");
    let selected = indexed
        .first_binding(TermKey {
            segment: 0,
            term: 3,
        })
        .expect("recursive row is isolated before its valid neighbor");
    assert_eq!(selected.triple, expected.reifier(3));
    assert_eq!(selected.diagnostics, expected.diagnostics);
    assert_eq!(
        selected.diagnostics[0].detail,
        expected.diagnostics[0].detail
    );
}

#[test]
fn stored_reader_preserves_order_and_pins_and_returns_original_storage_failures() {
    struct NativeRefusal;
    impl std::io::Read for NativeRefusal {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            Err(purrdf_hash::error::io_error(
                std::io::ErrorKind::Other,
                DictionaryError::Corrupt("original source refusal"),
            ))
        }
    }
    // A caller source may carry any native cause. Its type must not select the
    // external-storage protocol or break the resident reader's torn contract.
    let resident_refusal = purrdf_gts::reader::read_to_sink_from_reader(
        NativeRefusal,
        ReadOptions::default(),
        &mut OrderingSink::default(),
    );
    assert_eq!(resident_refusal.diagnostics[0].code, "EmptyFile");
    let mut transformed = Writer::new("rdf12");
    transformed.add_frame(
        "snapshot",
        None,
        Some(purrdf_lex::cbor::encode(&purrdf_lex::cbor::Value::Map(
            vec![(
                "terms".into(),
                purrdf_lex::cbor::Value::Array(vec![purrdf_gts::writer::term_to_wire(&Term::iri(
                    "https://example.org/transformed",
                ))]),
            )],
        ))),
        Some(&["gzip".to_owned()]),
        None,
    );
    let transformed = transformed.into_bytes();
    let valid = read_to_sink_with_dictionary(
        &transformed,
        ReadOptions::default(),
        &mut StoredTerms::default(),
        &mut OrderingSink::default(),
    )
    .expect("bounded transformed neighbour");
    assert_eq!(valid.diagnostics.len(), 0, "{:?}", valid.diagnostics);
    let (mut items, torn) = purrdf_gts::wire::iter_items(&transformed);
    assert!(torn.is_none());
    let purrdf_lex::cbor::Value::Map(frame) = &mut items[1].1 else {
        panic!("snapshot frame map");
    };
    purrdf_lex::assoc::insert(
        frame,
        "d".into(),
        purrdf_lex::cbor::Value::Bytes(b"invalid gzip".to_vec()),
    );
    let id = purrdf_gts::wire::content_id(frame);
    purrdf_lex::assoc::insert(frame, "id".into(), purrdf_lex::cbor::Value::Bytes(id));
    let mut corrupt = Vec::new();
    for (_, item) in items {
        corrupt.extend(purrdf_gts::wire::canonical(&item));
    }
    let resident = read_to_sink(
        &corrupt,
        false,
        None,
        &mut OrderingSink {
            replay_scratch: true,
            ..OrderingSink::default()
        },
    );
    let stored = read_to_sink_with_dictionary(
        &corrupt,
        ReadOptions::default(),
        &mut StoredTerms::default(),
        &mut OrderingSink {
            replay_scratch: true,
            ..OrderingSink::default()
        },
    )
    .expect("carrier corruption retains permissive diagnostics");
    assert_eq!(resident.diagnostics.len(), stored.diagnostics.len());
    for (expected, actual) in resident.diagnostics.iter().zip(&stored.diagnostics) {
        assert_eq!(
            (&actual.code, &actual.detail, actual.frame_index),
            (&expected.code, &expected.detail, expected.frame_index)
        );
    }
    assert_eq!(stored.diagnostics[0].code, "DamagedFrame");
    let refused = read_to_sink_with_dictionary(
        &transformed,
        ReadOptions::default(),
        &mut StoredTerms::default(),
        &mut OrderingSink {
            refuse_scratch: true,
            ..OrderingSink::default()
        },
    )
    .expect_err("supplied scratch failure cannot become an opaque successful read");
    assert_eq!(
        purrdf_testkit::error_capture::Capture::read(&refused).code,
        "gts-dictionary-io"
    );
    let data = three_frame_fixture();
    let mut resident = OrderingSink::default();
    let resident_read = read_to_sink(&data, false, None, &mut resident);
    assert_eq!(
        resident_read.diagnostics.len(),
        0,
        "{:?}",
        resident_read.diagnostics
    );
    let mut storage = StoredTerms::default();
    let dropped = Arc::clone(&storage.dropped);
    let mut stored = OrderingSink::default();
    let result =
        read_to_sink_with_dictionary(&data, ReadOptions::default(), &mut storage, &mut stored)
            .expect("stored reader accepts the valid neighbour");
    assert_eq!(result.diagnostics.len(), 0, "{:?}", result.diagnostics);
    assert_eq!(stored.log, resident.log);
    let lease = stored.leases[0].clone();
    drop(storage);
    drop(stored);
    assert_eq!(dropped.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert_eq!(lease.value.as_deref(), Some("http://example.org/s"));
    drop(lease);
    assert_eq!(dropped.load(std::sync::atomic::Ordering::SeqCst), 3);

    let mut storage = StoredTerms {
        fail_read: true,
        ..StoredTerms::default()
    };
    let error = read_to_sink_with_dictionary(
        &data,
        ReadOptions::default(),
        &mut storage,
        &mut OrderingSink::default(),
    )
    .expect_err("original host refusal must abort the drive");
    let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(&error);
    let mut original = None;
    while let Some(error) = cause {
        if let Some(found) = error.downcast_ref::<purrdf_testkit::error_capture::CallerRefusal>() {
            original = Some(found.limit);
            break;
        }
        cause = error.source();
    }
    assert_eq!(original, Some(u128::MAX));

    // Refuse reads at the actual row frame after all terms were introduced,
    // independently of the number of admission probes, and verify every production handler stops before output
    // or the following frame while preserving the host's original typed cause.
    let terms = purrdf_gts::reader::read(&data, false, None).terms;
    for (kind, event) in [
        ("quads", "quad:"),
        ("reifies", "reifier:"),
        ("annot", "annotation:"),
    ] {
        let mut writer = Writer::new("generic");
        writer.add_terms(&terms);
        match kind {
            "quads" => {
                writer.add_quads(&[(0, 1, 2, None)]);
            }
            "reifies" => {
                writer.add_reifies(&[(0, (0, 1, 2), None)]);
            }
            "annot" => {
                writer.add_annot(&[(0, 1, 2, None)]);
            }
            _ => unreachable!("the fixture names one production row handler"),
        }
        writer.add_blob(b"after-row", None, None);
        let bytes = writer.to_bytes();
        let mut accepted = OrderingSink::default();
        let neighbour = read_to_sink_with_dictionary(
            &bytes,
            ReadOptions::default(),
            &mut StoredTerms::default(),
            &mut accepted,
        )
        .unwrap();
        assert!(
            neighbour.diagnostics.is_empty(),
            "{kind}: {:?}",
            neighbour.diagnostics
        );
        assert!(
            accepted.log.iter().any(|entry| entry.starts_with(event)),
            "{kind}"
        );
        assert!(
            accepted.log.iter().any(|entry| entry.starts_with("blob:")),
            "{kind}"
        );
        let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut storage = StoredTerms {
            refuse_reads: Some(flag.clone()),
            ..StoredTerms::default()
        };
        let mut sink = OrderingSink {
            refuse_in_frame: Some((kind, flag)),
            ..OrderingSink::default()
        };
        let error =
            read_to_sink_with_dictionary(&bytes, ReadOptions::default(), &mut storage, &mut sink)
                .expect_err("row storage refusal cannot become a skipped row");
        assert_eq!(
            storage.refused_reads, 1,
            "{kind}: no reads after the first refusal"
        );
        assert!(
            !sink
                .log
                .iter()
                .any(|entry| entry.starts_with(event) || entry.starts_with("blob:")),
            "{kind}: no failed-row or subsequent-frame output"
        );
        assert_eq!(
            sink.leases.len(),
            terms.len(),
            "introduced owners remain pinned"
        );
        let mut source: Option<&(dyn std::error::Error + 'static)> = Some(&error);
        let mut original = None;
        while let Some(cause) = source {
            if let Some(cause) =
                cause.downcast_ref::<purrdf_testkit::error_capture::CallerRefusal>()
            {
                original = Some(cause.limit);
                break;
            }
            source = cause.source();
        }
        assert_eq!(original, Some(u128::MAX), "{kind}");
    }

    let mut storage = StoredTerms {
        omit_read: true,
        ..StoredTerms::default()
    };
    let error = read_to_sink_with_dictionary(
        &data,
        ReadOptions::default(),
        &mut storage,
        &mut OrderingSink::default(),
    )
    .expect_err("an absent persisted entry cannot yield a short successful answer");
    assert_eq!(
        purrdf_testkit::error_capture::Capture::read(&error).code,
        "gts-dictionary-missing"
    );
}

/// A single-segment fixture with three frames, each producing a known,
/// non-empty set of rows: a `terms` frame (3 term rows), a `quads` frame (1
/// quad row), and a `blob` frame (1 blob row).
fn three_frame_fixture() -> Vec<u8> {
    use purrdf_gts::model::TermKind;

    let mut w = Writer::new("generic");
    w.add_terms(&[
        Term {
            kind: TermKind::Iri,
            value: Some("http://example.org/s".to_string()),
            datatype: None,
            lang: None,
            direction: None,
            reifier: None,
            triple: None,
        },
        Term {
            kind: TermKind::Iri,
            value: Some("http://example.org/p".to_string()),
            datatype: None,
            lang: None,
            direction: None,
            reifier: None,
            triple: None,
        },
        Term {
            kind: TermKind::Literal,
            value: Some("o".to_string()),
            datatype: None,
            lang: None,
            direction: None,
            reifier: None,
            triple: None,
        },
    ]);
    w.add_quads(&[(0, 1, 2, None)]);
    w.add_blob(b"provenance-ordering-fixture", None, None);
    w.to_bytes()
}

/// Falsifiable regression test for the `StreamingSink::frame` contract:
/// "fired once per frame **before its rows are processed**"
/// (`purrdf_gts::reader::StreamingSink::frame`).
///
/// Drives [`read_to_sink`] over a fixture whose three frames each carry a
/// known, non-empty row set, and asserts the interleaved event log is
/// exactly `[frame, row*]` per frame, in file order. If `frame()` ever fires
/// after (or interleaved with a gap after) that frame's own rows, the block
/// boundary this test walks will not start with a `frame:` tag and the
/// assertion below fails.
#[test]
fn frame_event_precedes_its_own_row_events_for_every_frame() {
    let data = three_frame_fixture();

    let mut sink = OrderingSink::default();
    let result = read_to_sink(&data, false, None, &mut sink);
    assert!(result.diagnostics.is_empty(), "fixture must fold cleanly");

    // Expected `(frame tag, row count)` blocks in file order.
    let expected_blocks = [("frame:0:0", 3usize), ("frame:0:1", 1), ("frame:0:2", 1)];

    let mut cursor = 0usize;
    for (frame_tag, row_count) in expected_blocks {
        assert_eq!(
            sink.log.get(cursor).map(String::as_str),
            Some(frame_tag),
            "expected {frame_tag} at log position {cursor}; full log: {:?}",
            sink.log
        );
        cursor += 1;
        for offset in 0..row_count {
            let entry = sink.log.get(cursor + offset).map(String::as_str);
            assert!(
                entry.is_some_and(|tag| !tag.starts_with("frame:")),
                "row #{offset} of {frame_tag} was not a row event (got {entry:?}); \
                 frame() must fire before its rows — full log: {:?}",
                sink.log
            );
        }
        cursor += row_count;
    }
    assert_eq!(
        cursor,
        sink.log.len(),
        "unexpected trailing events after the last frame's rows: {:?}",
        sink.log
    );
}

/// Every transformed frame kind folds identically through caller scratch and
/// resident decoding: the same event log, diagnostics and segment metadata.
///
/// Terms, quads, reifies and annot spool row by row; meta, suppress, index,
/// opaque and an unknown kind spool and then materialize the value they keep.
/// A suppression changes the dataset, so the comparison also requires the
/// event to arrive and the suppression to be recorded.
#[test]
fn every_transformed_frame_kind_folds_the_same_through_scratch_and_resident() {
    use purrdf_gts::writer::FrameOptions;
    use purrdf_lex::cbor::Value;

    let mut plain = Writer::new("rdf12");
    plain.add_terms(&[
        Term::iri("https://example.org/s"),
        Term::iri("https://example.org/p"),
        Term::iri("https://example.org/o"),
    ]);
    plain.add_quads(&[(0, 1, 2, None)]);
    plain.add_reifies(&[(0, (0, 1, 2), None)]);
    plain.add_annot(&[(0, 1, 2, None)]);
    plain.add_meta(Value::Map(vec![("title".into(), "chunked".into())]));
    plain.add_suppress(
        vec![Value::Map(vec![("quad".into(), 0.into())])],
        Some("withdrawn"),
        None,
    );
    plain.add_frame(
        "index",
        Some(Value::Map(vec![
            ("count".into(), 1.into()),
            ("head".into(), Value::Bytes(vec![7; 32])),
            ("mmr".into(), Value::Bytes(vec![0; 32])),
        ])),
        None,
        None,
        None,
    );
    plain.add_frame(
        "opaque",
        Some(Value::Map(vec![
            ("id".into(), Value::Bytes(vec![1, 2, 3])),
            ("type".into(), "sealed".into()),
            ("reason".into(), "no-key".into()),
        ])),
        None,
        None,
        None,
    );
    plain.add_frame(
        "zz-unknown",
        Some(Value::Map(vec![("any".into(), 1.into())])),
        None,
        None,
        None,
    );
    let (items, torn) = purrdf_gts::wire::iter_items(&plain.into_bytes());
    assert!(torn.is_none());
    let rebuild = |transform: bool| {
        let mut writer = Writer::new("rdf12");
        for (_, frame) in items.iter().skip(1) {
            let Value::Map(entries) = frame else {
                panic!("frame map");
            };
            let kind = purrdf_gts::wire::map_get(entries, "t")
                .and_then(Value::as_text)
                .expect("frame type");
            writer
                .add_frame_with_options(
                    kind,
                    FrameOptions {
                        payload: purrdf_gts::wire::map_get(entries, "d").cloned(),
                        transform: if transform {
                            vec!["zstd".into()]
                        } else {
                            Vec::new()
                        },
                        ..FrameOptions::default()
                    },
                )
                .expect("frame");
        }
        writer.into_bytes()
    };
    let frames = items.len() - 1;
    let transformed = rebuild(true);

    let mut resident_sink = OrderingSink::default();
    let resident = read_to_sink(&transformed, false, None, &mut resident_sink);
    let mut spooled_sink = OrderingSink {
        replay_scratch: true,
        ..OrderingSink::default()
    };
    let spooled = read_to_sink(&transformed, false, None, &mut spooled_sink);

    assert_eq!(resident_sink.scratch_opened, 0);
    assert_eq!(
        spooled_sink.scratch_opened, frames,
        "each transformed frame opens exactly one scratch"
    );
    assert_eq!(spooled_sink.log, resident_sink.log);
    assert!(
        spooled_sink
            .log
            .iter()
            .any(|event| event.starts_with("suppression:0:1:Some(\"withdrawn\")")),
        "the suppression reaches the sink: {:?}",
        spooled_sink.log
    );
    assert_eq!(
        spooled
            .diagnostics
            .iter()
            .map(|d| (&d.code, &d.detail, d.frame_index))
            .collect::<Vec<_>>(),
        resident
            .diagnostics
            .iter()
            .map(|d| (&d.code, &d.detail, d.frame_index))
            .collect::<Vec<_>>()
    );
    assert!(
        spooled
            .diagnostics
            .iter()
            .any(|d| d.code == "UnknownFrameType"),
        "the unknown kind is reported: {:?}",
        spooled.diagnostics
    );
    assert!(
        spooled
            .diagnostics
            .iter()
            .any(|d| d.code == "IndexMmrError"),
        "the index frame's mmr is checked: {:?}",
        spooled.diagnostics
    );
    assert_eq!(spooled.segment_meta, resident.segment_meta);
    assert!(
        spooled.segment_meta[0]
            .iter()
            .any(|(key, value)| key == "title" && value.as_text() == Some("chunked")),
        "meta frame content is folded"
    );
    // The same read of the untransformed source is the oracle for both.
    let mut plain_sink = OrderingSink::default();
    let oracle = read_to_sink(&rebuild(false), false, None, &mut plain_sink);
    assert_eq!(spooled.segment_meta, oracle.segment_meta);
    let graph = purrdf_gts::reader::read(&transformed, false, None);
    assert_eq!(graph.suppressions.len(), 1);
}

/// A transformed frame whose decoded bytes are not one CBOR item is reported
/// with the same diagnostic code and frame index through scratch as resident.
/// The detail text comes from the decoder that met the bytes and may differ.
#[test]
fn malformed_transformed_cbor_keeps_its_diagnostic_code_through_scratch() {
    use purrdf_gts::writer::FrameOptions;

    let mut writer = Writer::new("rdf12");
    writer
        .add_frame_with_options(
            "terms",
            FrameOptions {
                // A map header promising one pair, then nothing.
                raw: Some(vec![0xa1]),
                transform: vec!["zstd".into()],
                ..FrameOptions::default()
            },
        )
        .expect("malformed transformed frame");
    let bytes = writer.into_bytes();
    let resident = read_to_sink(&bytes, false, None, &mut OrderingSink::default());
    let mut sink = OrderingSink {
        replay_scratch: true,
        ..OrderingSink::default()
    };
    let spooled = read_to_sink(&bytes, false, None, &mut sink);
    assert_eq!(sink.scratch_opened, 1);
    let keys = |result: &purrdf_gts::reader::StreamingReadResult| {
        result
            .diagnostics
            .iter()
            .map(|d| (d.code.clone(), d.frame_index))
            .collect::<Vec<_>>()
    };
    assert!(
        !keys(&resident).is_empty(),
        "the malformed frame is reported"
    );
    assert_eq!(keys(&spooled), keys(&resident));
}

fn two_term_snapshot() -> Vec<u8> {
    use purrdf_gts::writer::FrameOptions;
    use purrdf_lex::cbor::Value;

    let term = |iri: &str| Value::Map(vec![("k".into(), 0.into()), ("v".into(), iri.into())]);
    let mut writer = Writer::new("rdf12");
    writer
        .add_frame_with_options(
            "snapshot",
            FrameOptions {
                payload: Some(Value::Map(vec![(
                    "terms".into(),
                    Value::Array(vec![
                        term("https://example.org/a"),
                        term("https://example.org/b"),
                    ]),
                )])),
                transform: vec!["zstd".into()],
                ..FrameOptions::default()
            },
        )
        .expect("snapshot");
    writer.into_bytes()
}

/// A scratch that fails to open during admission stops the read before any
/// callback, even though the same scratch would open for the real drive.
///
/// With terms limited to one, a read that skipped the failed frame in admission
/// would deliver the first term and then refuse the second. The neighbour with
/// a working scratch imports both terms under an adequate limit.
#[test]
fn a_transient_scratch_failure_in_admission_publishes_no_callbacks() {
    let bytes = two_term_snapshot();
    let mut limits = GtsReadLimits::UNBOUNDED;
    limits.terms = 1;

    let mut sink = OrderingSink {
        replay_scratch: true,
        fail_first_scratch: true,
        ..OrderingSink::default()
    };
    let (result, _) = purrdf_gts::reader::read_to_sink_with_limits(
        &bytes,
        ReadOptions::default(),
        limits,
        &mut sink,
    )
    .expect("a scratch failure is a diagnostic, not a limit refusal");
    assert!(
        !sink.log.iter().any(|event| event.starts_with("term:")),
        "no term callback precedes the refusal: {:?}",
        sink.log
    );
    assert_eq!(sink.scratch_opened, 1, "the real drive never ran");
    let [diagnostic] = result.diagnostics.as_slice() else {
        panic!(
            "only the scratch diagnostic is returned: {:?}",
            result.diagnostics
        );
    };
    assert_eq!(
        diagnostic.code,
        purrdf_gts::reader::SCRATCH_FAILURE_DIAGNOSTIC
    );
    assert_eq!(diagnostic.frame_index, None);
    assert_eq!(
        sink.diagnostics.len(),
        1,
        "the sink received the diagnostic"
    );
    assert_eq!(sink.diagnostics[0].code, diagnostic.code);
    let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(
        sink.diagnostics[0]
            .native_cause()
            .expect("the diagnostic keeps its native cause"),
    );
    let mut original = false;
    while let Some(error) = cause {
        original |= error
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.to_string() == "transient scratch failure");
        cause = error.source();
    }
    assert!(
        original,
        "the original storage failure is in the cause chain"
    );

    let mut storage = StoredTerms::default();
    let mut sink = OrderingSink {
        replay_scratch: true,
        fail_first_scratch: true,
        ..OrderingSink::default()
    };
    let error = read_to_sink_with_dictionary_and_limits(
        &bytes,
        ReadOptions::default(),
        limits,
        &mut storage,
        &mut sink,
    )
    .expect_err("the admission scratch failure is returned");
    assert_eq!(
        purrdf_testkit::error_capture::Capture::read(&error).code,
        "gts-dictionary-io"
    );
    assert!(sink.log.is_empty(), "no callback fired: {:?}", sink.log);
    assert_eq!(storage.commits, 0);

    // Neighbour: a working scratch, and a limit that admits both terms.
    let mut limits = GtsReadLimits::UNBOUNDED;
    limits.terms = 2;
    let mut sink = OrderingSink {
        replay_scratch: true,
        ..OrderingSink::default()
    };
    purrdf_gts::reader::read_to_sink_with_limits(&bytes, ReadOptions::default(), limits, &mut sink)
        .expect("a working scratch imports");
    assert_eq!(
        sink.log
            .iter()
            .filter(|event| event.starts_with("term:"))
            .count(),
        2
    );
}

/// Each operation of the scratch, not only its open, stops admission with the
/// dedicated diagnostic and no other callback.
#[test]
fn a_scratch_operation_failure_in_admission_publishes_no_callbacks() {
    let bytes = two_term_snapshot();
    for fault in ["write", "zero-write", "seek", "read", "finish"] {
        let mut sink = OrderingSink {
            replay_scratch: true,
            scratch_fault: Some(fault),
            ..OrderingSink::default()
        };
        let (result, _) = purrdf_gts::reader::read_to_sink_with_limits(
            &bytes,
            ReadOptions::default(),
            GtsReadLimits::UNBOUNDED,
            &mut sink,
        )
        .expect("a scratch failure is a diagnostic, not a limit refusal");
        assert!(
            sink.log.is_empty(),
            "{fault}: callbacks fired: {:?}",
            sink.log
        );
        assert_eq!(sink.scratch_opened, 1, "{fault}: the real drive never ran");
        let [diagnostic] = result.diagnostics.as_slice() else {
            panic!("{fault}: {:?}", result.diagnostics);
        };
        assert_eq!(
            diagnostic.code,
            purrdf_gts::reader::SCRATCH_FAILURE_DIAGNOSTIC
        );
    }
}
