// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Whole-read admission: the limit check that precedes the real drive.
//!
//! Admission spools each transformed frame to the same caller scratch the fold
//! will use, so it never decodes a frame into one allocation sized to the frame.
//! A scratch that fails to open, or fails while the frame is spooled, stops
//! admission with the original failure as the native cause, before any callback
//! reaches the real sink.

use super::{
    Diagnostic, DictionaryError, GtsReadLimitError, GtsReadLimits, GtsReadUsage, ReadOptions,
    SCRATCH_FAILURE_DIAGNOSTIC, StreamingSink, cbor, check_sequence_envelope, merge_envelope_shape,
    read_to_sink_limited_with_envelope,
};
use std::cell::RefCell;
use std::io::{Read, Seek, SeekFrom, Write};
use std::rc::Rc;
use std::sync::Arc;

/// A scratch failure that stopped admission.
#[derive(Debug)]
pub(super) struct ScratchFailure {
    /// The original failure, kept as the source of every error built from it.
    pub(super) cause: Arc<std::io::Error>,
}

impl ScratchFailure {
    /// The failure as an I/O error whose source chain holds the original.
    pub(super) fn io_error(&self) -> std::io::Error {
        std::io::Error::new(self.cause.kind(), Arc::clone(&self.cause))
    }

    /// The dedicated diagnostic for this failure.
    ///
    /// Its native cause is the dictionary I/O error wrapping the original
    /// failure. The detail names the stage and never renders the cause, which
    /// belongs to the caller's storage.
    pub(super) fn diagnostic(&self) -> Diagnostic {
        Diagnostic {
            code: SCRATCH_FAILURE_DIAGNOSTIC.into(),
            detail: "frame scratch storage failed during whole-read admission".into(),
            frame_index: None,
            cause: None,
        }
        .with_native_cause(DictionaryError::from(self.io_error()))
    }
}

/// The outcome of an admission pass that met no limit refusal.
pub(super) struct Admitted {
    pub(super) usage: GtsReadUsage,
    pub(super) envelope: GtsReadUsage,
    /// Set when scratch failed: the frame was not admitted and the real drive
    /// must not run.
    pub(super) scratch_failure: Option<ScratchFailure>,
}

type Failure = Rc<RefCell<Option<Arc<std::io::Error>>>>;

fn record(failure: &Failure, error: std::io::Error) -> std::io::Error {
    if error.kind() == std::io::ErrorKind::Interrupted && error.get_ref().is_none() {
        return error;
    }
    let shared = Arc::new(error);
    failure
        .borrow_mut()
        .get_or_insert_with(|| Arc::clone(&shared));
    std::io::Error::new(shared.kind(), shared)
}

/// Scratch that records the first failure of any operation.
struct Recording {
    inner: Box<dyn cbor::ReplayStorage>,
    failure: Failure,
}

impl Read for Recording {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        self.inner
            .read(bytes)
            .map_err(|error| record(&self.failure, error))
    }
}

impl Write for Recording {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.inner
            .write(bytes)
            .map_err(|error| record(&self.failure, error))
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner
            .flush()
            .map_err(|error| record(&self.failure, error))
    }
}

impl Seek for Recording {
    fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
        self.inner
            .seek(position)
            .map_err(|error| record(&self.failure, error))
    }
}

impl cbor::ReplayStorage for Recording {
    fn finish(&mut self) -> std::io::Result<()> {
        self.inner
            .finish()
            .map_err(|error| record(&self.failure, error))
    }
}

struct Preflight<'a> {
    real: Option<&'a mut dyn StreamingSink>,
    failure: Failure,
}

impl StreamingSink for Preflight<'_> {
    fn frame_scratch(&mut self) -> Option<std::io::Result<Box<dyn cbor::ReplayStorage>>> {
        let opened = self.real.as_deref_mut()?.frame_scratch()?;
        Some(match opened {
            Ok(inner) => Ok(Box::new(Recording {
                inner,
                failure: Rc::clone(&self.failure),
            })),
            Err(error) => Err(record(&self.failure, error)),
        })
    }
}

/// Admit a complete input before the real drive.
///
/// `scratch` is the sink the real drive will feed. Admission opens its frame
/// scratch for each transformed non-blob frame and spools the frame exactly as
/// the fold does. With no scratch, or with a content key, the frame decodes
/// resident, as the legacy readers do.
///
/// A scratch failure while opening or using the scratch is retained with its
/// native cause in [`Admitted::scratch_failure`], so the caller stops before the
/// real drive and no sink callback precedes the refusal. A limit refusal takes
/// precedence over a scratch failure.
pub(super) fn check_read_limits_with_envelope(
    data: &[u8],
    options: ReadOptions<'_>,
    limits: GtsReadLimits,
    scratch: Option<&mut dyn StreamingSink>,
) -> Result<Admitted, GtsReadLimitError> {
    let envelope = check_sequence_envelope(data, limits)?;
    let failure = Failure::default();
    let mut sink = Preflight {
        real: scratch,
        failure: Rc::clone(&failure),
    };
    let (_, mut usage, mut error) =
        read_to_sink_limited_with_envelope(data, options, limits, &mut sink, envelope.work);
    merge_envelope_shape(&mut usage, envelope);
    if let Some(error) = error.as_mut() {
        merge_envelope_shape(&mut error.usage, envelope);
    }
    if let Some(error) = error {
        return Err(error);
    }
    let scratch_failure = failure
        .borrow_mut()
        .take()
        .map(|cause| ScratchFailure { cause });
    Ok(Admitted {
        usage,
        envelope,
        scratch_failure,
    })
}
