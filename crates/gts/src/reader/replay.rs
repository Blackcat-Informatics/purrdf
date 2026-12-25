// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Snapshot interpretation over native admitted CBOR replay ranges.

use super::{
    BLOB_BUDGET_DIAGNOSTIC, BlobContent, BlobPayload, BlobRefusalKind, FoldError, Folder,
    PayloadCause, PayloadError, Read, StreamingSink, TermIdBase, Value, ValueRef, cbor,
    digest_label,
};

/// Mark host replay failures at their boundary, leaving codec/source failures
/// on the production reader's existing damaged-payload diagnostic path.
struct DictionaryReplay(Box<dyn cbor::ReplayStorage>);

fn replay_io(error: std::io::Error) -> std::io::Error {
    purrdf_hash::error::io_error(
        std::io::ErrorKind::Other,
        crate::dictionary::DictionaryError::from(error),
    )
}
fn replay_transfer(error: std::io::Error) -> std::io::Error {
    if error.kind() == std::io::ErrorKind::Interrupted && error.get_ref().is_none() {
        error
    } else {
        replay_io(error)
    }
}
impl Read for DictionaryReplay {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        self.0.read(bytes).map_err(replay_transfer)
    }
}
impl std::io::Write for DictionaryReplay {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.write(bytes).map_err(replay_transfer)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush().map_err(replay_io)
    }
}
impl std::io::Seek for DictionaryReplay {
    fn seek(&mut self, position: std::io::SeekFrom) -> std::io::Result<u64> {
        self.0.seek(position).map_err(replay_io)
    }
}
impl cbor::ReplayStorage for DictionaryReplay {
    fn finish(&mut self) -> std::io::Result<()> {
        self.0.finish().map_err(replay_io)
    }
}

impl Folder<'_, '_, '_> {
    /// Fold one transformed non-blob frame through caller scratch.
    ///
    /// The transform chain decodes straight into `scratch`, so no allocation is
    /// sized to the decoded frame; the frame's rows or entries are then read
    /// back one at a time. Row frames hold one row at a time, a snapshot holds
    /// one row or one blob chunk, and the small map frames (`meta`, `suppress`,
    /// `index`, `opaque`) materialize only the value they retain.
    pub(super) fn spool_frame(
        &mut self,
        frame: &[(Value, Value)],
        ftype: &str,
        index: u64,
        data: Option<ValueRef<'_>>,
        ids: &[Value],
        scratch: std::io::Result<Box<dyn cbor::ReplayStorage>>,
    ) -> Result<(), PayloadError> {
        let stored = self.stored_terms.is_some();
        let mut scratch: Box<dyn cbor::ReplayStorage> = if stored {
            Box::new(DictionaryReplay(
                scratch.map_err(crate::dictionary::DictionaryError::from)?,
            ))
        } else {
            scratch?
        };
        let bytes = data
            .and_then(ValueRef::byte_chunks)
            .ok_or(PayloadError::Damaged(PayloadCause::TransformedNotBytes))?;
        let codecs = super::payload::resolve_codecs(&self.catalog, ids)?;
        let limit = self.decode_limit(false).unwrap_or(usize::MAX);
        let work_limit = self
            .sink
            .as_deref()
            .and_then(StreamingSink::transform_work_limit)
            .unwrap_or(usize::MAX);
        let (mut source, transform_work) = match crate::codec::decode_chain_reader_with_work_limit(
            &codecs, bytes, limit, work_limit,
        ) {
            Ok(source) => source,
            Err(error) => {
                let cause = PayloadError::from(error.cause);
                let accounted = self.account_transform_work(error.work.total())?;
                if !error.work.refused() {
                    if accounted {
                        self.report_accounted_decoded_refusal(false, &cause);
                    } else {
                        self.report_decoded_refusal(false, &cause);
                    }
                }
                if !self.sink_accepting() {
                    return Err(PayloadError::Cancelled);
                }
                return Err(cause);
            }
        };
        let spooled = match cbor::spool_item(&mut source, &mut *scratch, cbor::Limits::DEFAULT) {
            Ok(spooled) => spooled,
            Err(error) => {
                let cause = PayloadError::from(error);
                let accounted = self.account_transform_work(transform_work.total())?;
                if !transform_work.refused() {
                    if accounted {
                        self.report_accounted_decoded_refusal(false, &cause);
                    } else {
                        self.report_decoded_refusal(false, &cause);
                    }
                }
                if !self.sink_accepting() {
                    return Err(PayloadError::Cancelled);
                }
                return Err(cause);
            }
        };
        let decoded_len = spooled.item().encoded_len();
        let accounted = self.account_transform_work(transform_work.total())?;
        if let Some(sink) = self.sink.as_deref_mut() {
            if accounted {
                sink.decoded_payload_accounted(false, decoded_len);
            } else {
                sink.decoded_payload(false, decoded_len);
            }
            if !sink.continue_reading() {
                return Ok(());
            }
        }
        let mut replay = cbor::ReplayBuffer::new(scratch)?;
        self.fold_spooled(frame, ftype, spooled.item(), &mut replay, index)
            .map_err(|error| match error {
                PayloadError::Damaged(PayloadCause::Cbor(cause)) if stored => {
                    PayloadError::Dictionary(crate::dictionary::DictionaryError::Replay(cause))
                }
                error => error,
            })?;
        if !self.sink_accepting() {
            return Ok(());
        }
        spooled.verify(&mut replay).map_err(|cause| {
            if stored {
                PayloadError::Dictionary(crate::dictionary::DictionaryError::Replay(cause))
            } else {
                cause.into()
            }
        })?;
        if !self.sink_accepting() {
            return Ok(());
        }
        replay.into_inner().finish()?;
        Ok(())
    }

    fn fold_spooled<R: Read + std::io::Seek + ?Sized>(
        &mut self,
        frame: &[(Value, Value)],
        ftype: &str,
        payload: cbor::ItemRange,
        replay: &mut R,
        index: u64,
    ) -> Result<(), PayloadError> {
        match ftype {
            "snapshot" => self.h_snapshot_range(payload, replay, index),
            "terms" | "quads" | "reifies" | "annot" => {
                let kind = match ftype {
                    "terms" => 0,
                    "quads" => 1,
                    "reifies" => 2,
                    _ => 3,
                };
                let Some(mut rows) = payload.array(replay)? else {
                    if kind == 2 {
                        self.diag(FoldError::ReifiesArray { snapshot: false }, index);
                    }
                    return Ok(());
                };
                self.fold_rows(kind, &mut rows, replay, index, TermIdBase(0))
            }
            "meta" => {
                self.h_meta(&payload.decode(replay)?);
                Ok(())
            }
            "suppress" => {
                self.h_suppress(&payload.decode(replay)?);
                Ok(())
            }
            "index" => {
                // Only `count`, `head` and `mmr` are read; every other field is
                // skipped in place, so an oversized ignored value never decodes.
                let fields = payload.first_fields(replay, ["count", "head", "mmr"])?;
                let mut entries = Vec::with_capacity(3);
                for (name, field) in ["count", "head", "mmr"].into_iter().zip(fields) {
                    if let Some(field) = field {
                        entries.push((Value::Text(name.into()), field.decode(replay)?));
                    }
                }
                self.h_index(&Value::Map(entries), index);
                Ok(())
            }
            "opaque" => {
                self.h_opaque(&payload.decode(replay)?);
                Ok(())
            }
            _ => {
                self.opaque(frame, ftype, "unknown-frame-type");
                if self.sink_accepting() {
                    self.diag(
                        FoldError::UnknownFrameType {
                            frame_type: ftype.to_string(),
                        },
                        index,
                    );
                }
                Ok(())
            }
        }
    }

    /// Fold the rows of one array a row at a time: `kind` 0 terms, 1 quads,
    /// 2 reifiers, 3 annotations.
    fn fold_rows<R: Read + std::io::Seek + ?Sized>(
        &mut self,
        kind: u8,
        rows: &mut cbor::RangeCursor,
        replay: &mut R,
        index: u64,
        base: TermIdBase,
    ) -> Result<(), PayloadError> {
        while let Some(row) = rows.next(replay)? {
            if !self.sink_accepting() {
                return Ok(());
            }
            let value = row.decode(replay)?;
            match kind {
                0 => self.h_term_row(&value, index, base)?,
                1 => self.h_quad_row(ValueRef::Owned(&value), index, base)?,
                2 => self.h_reifier_row(ValueRef::Owned(&value), index, base)?,
                _ => self.h_annotation_row(ValueRef::Owned(&value), index, base)?,
            }
            if !self.sink_accepting() {
                return Ok(());
            }
        }
        Ok(())
    }

    fn h_snapshot_range<R: Read + std::io::Seek + ?Sized>(
        &mut self,
        payload: cbor::ItemRange,
        replay: &mut R,
        index: u64,
    ) -> Result<(), PayloadError> {
        if payload.major(replay)? != 5 {
            return Ok(());
        }
        let base = TermIdBase(self.terms().len());
        let [terms, quads, reifies, annot, blobs, meta] = payload.first_fields(
            replay,
            ["terms", "quads", "reifies", "annot", "blobs", "meta"],
        )?;
        for (kind, field) in [(0, terms), (1, quads), (2, reifies), (3, annot)] {
            if !self.sink_accepting() {
                return Ok(());
            }
            let Some(field) = field else {
                continue;
            };
            if kind == 2 && field.major(replay)? == 5 {
                self.diag(FoldError::ReifiesArray { snapshot: true }, index);
                continue;
            }
            let Some(mut rows) = field.array(replay)? else {
                continue;
            };
            self.fold_rows(kind, &mut rows, replay, index, base)?;
        }
        if let Some(blobs) = blobs
            && let Some(mut entries) = blobs.map(replay)?
        {
            let ceiling = self
                .sink
                .as_deref()
                .and_then(StreamingSink::embedded_blob_limit);
            while let Some((_, value)) = entries.next(replay)? {
                if !self.sink_accepting() {
                    return Ok(());
                }
                let Some(mut bytes) = value.byte_reader(replay)? else {
                    continue;
                };
                let mut digest = purrdf_hash::blake3::Hasher::new();
                let mut length = 0usize;
                let mut scratch = [0; 8192];
                loop {
                    let count = match bytes.read(&mut scratch) {
                        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                        result => result?,
                    };
                    if count == 0 {
                        break;
                    }
                    digest.update(&scratch[..count]);
                    // Payload chunks are disjoint inside one admitted item's
                    // addressable extent, so their sum fits usize.
                    length += count;
                }
                let digest = digest_label(digest.finalize().as_bytes());
                if let Some(limit) = ceiling
                    && length > limit
                {
                    if let Some(sink) = self.sink.as_deref_mut() {
                        sink.embedded_blob_refused(length, limit);
                        if !sink.continue_reading() {
                            return Ok(());
                        }
                    }
                    let error = PayloadError::Budget(PayloadCause::SnapshotBlobLimit {
                        actual: length,
                        limit,
                    });
                    let detail = error.diagnostic_detail();
                    self.emit_blob_refusal(
                        (BlobRefusalKind::ByteBudget, &error),
                        Some(&digest),
                        true,
                        None,
                        length,
                        &detail,
                    );
                    if !self.sink_accepting() {
                        return Ok(());
                    }
                    self.diag_native(
                        error.diagnostic_code(BLOB_BUDGET_DIAGNOSTIC),
                        error,
                        detail,
                        index,
                    );
                    if !self.sink_accepting() {
                        return Ok(());
                    }
                    continue;
                }
                if let Some(sink) = self.sink.as_deref_mut() {
                    sink.embedded_blob(length);
                    if !sink.continue_reading() {
                        return Ok(());
                    }
                }
                let mut bytes = value
                    .byte_reader(replay)?
                    .ok_or(PayloadError::Damaged(PayloadCause::BlobNotBytes))?;
                if let Some(sink) = self.sink.as_deref_mut() {
                    let metadata = self.blob_meta_index.get(&self.g.blob_meta, &digest);
                    sink.blob(self.segment_index, &digest, metadata);
                    if !sink.continue_reading() {
                        return Ok(());
                    }
                    sink.blob_payload(BlobPayload {
                        segment_index: self.segment_index,
                        digest: &digest,
                        digest_computed: true,
                        metadata,
                        metadata_declared: false,
                        bytes: BlobContent::Reader {
                            source: &mut bytes,
                            len: length,
                        },
                        payload_present: true,
                        encoded_len: length,
                        codecs: &[],
                    });
                    if !sink.continue_reading() {
                        return Ok(());
                    }
                }
            }
        }
        if let Some(meta) = meta
            && let Some(mut entries) = meta.map(replay)?
        {
            while let Some((key, value)) = entries.next(replay)? {
                if !self.sink_accepting() {
                    return Ok(());
                }
                let key = key.decode(replay)?;
                let key = key
                    .as_text()
                    .map_or_else(|| format!("{key:?}"), str::to_owned);
                if !self.g.meta.iter().any(|(existing, _)| existing == &key)
                    && let Some(sink) = self.sink.as_deref_mut()
                {
                    sink.metadata_entries(1);
                    if !sink.continue_reading() {
                        return Ok(());
                    }
                }
                self.g.set_meta(key, value.decode(replay)?);
                if !self.sink_accepting() {
                    return Ok(());
                }
            }
        }
        Ok(())
    }
}
