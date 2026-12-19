// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! `purrdf_graph_*`: a copy-on-write mutable graph branched off a frozen
//! dataset, then re-frozen.

use purrdf_core::{DatasetMut, GraphExistenceMode, MutableDataset, QuadValues};

use crate::error::PurrdfError;
use crate::handles::PurrdfDataset;
use crate::handles::{free_handle, into_handle};
use crate::status::PurrdfStatus;
use crate::term::{PurrdfTermView, view_to_value};

/// A copy-on-write mutable graph: a suppression-delta over a frozen base
/// dataset. Single-threaded mutable — NOT `Sync`; do not touch one from two
/// threads. Release with `purrdf_graph_free`.
#[derive(Debug)]
pub struct PurrdfGraph(pub(crate) MutableDataset);

/// Named graphs retain their empty slot until DROP or explicit withdrawal.
/// Pass this selector explicitly to graph construction and governed UPDATE.
pub const PURRDF_GRAPH_EXISTENCE_REMEMBER_EMPTY: i32 = 0;

/// Explicit opt-out: a graph is withdrawn when its last physical row is removed.
pub const PURRDF_GRAPH_EXISTENCE_IMPLICIT: i32 = 1;

/// Decode a raw C selector without ever constructing an invalid Rust enum.
pub(crate) const fn graph_existence(raw: i32) -> Option<GraphExistenceMode> {
    match raw {
        PURRDF_GRAPH_EXISTENCE_REMEMBER_EMPTY => Some(GraphExistenceMode::RememberEmpty),
        PURRDF_GRAPH_EXISTENCE_IMPLICIT => Some(GraphExistenceMode::Implicit),
        _ => None,
    }
}

pub(crate) fn decode_graph_existence(
    raw: i32,
    entry: &str,
) -> Result<GraphExistenceMode, PurrdfError> {
    graph_existence(raw).ok_or_else(|| {
        PurrdfError::new(
            PurrdfStatus::InvalidArgument,
            format!(
                "invalid graph existence {raw} in {entry}: pass \
                 PURRDF_GRAPH_EXISTENCE_REMEMBER_EMPTY (0) or \
                 PURRDF_GRAPH_EXISTENCE_IMPLICIT (1)"
            ),
        )
    })
}

/// Build an owned value-quad from the three required term views and the optional
/// graph view.
unsafe fn quad_from_views(
    s: *const PurrdfTermView,
    p: *const PurrdfTermView,
    o: *const PurrdfTermView,
    g: *const PurrdfTermView,
) -> Result<QuadValues, PurrdfError> {
    unsafe {
        let s = view_to_value(&*s)?;
        let p = view_to_value(&*p)?;
        let o = view_to_value(&*o)?;
        let g = if g.is_null() {
            None
        } else {
            Some(view_to_value(&*g)?)
        };
        Ok(QuadValues { s, p, o, g })
    }
}

/// Branch a single-threaded mutable COW graph off a frozen dataset. `*out_graph`
/// is a caller-owned handle (free with `purrdf_graph_free`); the source dataset
/// is unaffected and may be freed independently. `graph_existence` is an explicit
/// choice: [`PURRDF_GRAPH_EXISTENCE_REMEMBER_EMPTY`] retains an empty named slot;
/// [`PURRDF_GRAPH_EXISTENCE_IMPLICIT`] withdraws it when its last row is removed.
/// Any other selector returns `PURRDF_STATUS_INVALID_ARGUMENT` without writing
/// `*out_graph`.
///
/// # Safety
/// `dataset` must be a live handle; `out_graph` must be writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn purrdf_graph_from_dataset(
    dataset: *const PurrdfDataset,
    graph_existence: i32,
    out_graph: *mut *mut PurrdfGraph,
) -> i32 {
    unsafe {
        ffi_guard!(PurrdfStatus::Panic as i32, {
            if dataset.is_null() || out_graph.is_null() {
                return PurrdfStatus::NullPointer as i32;
            }
            let Some(mode) = self::graph_existence(graph_existence) else {
                return PurrdfStatus::InvalidArgument as i32;
            };
            let base = PurrdfDataset::handle(dataset).clone();
            *out_graph = into_handle(PurrdfGraph(MutableDataset::new_with_graph_existence(
                base, mode,
            )));
            PurrdfStatus::Ok as i32
        })
    }
}

/// Insert a value-quad into the effective set. `s`/`p`/`o` are required input
/// term views; `g` may be null (default graph). `out_changed` (nullable)
/// receives `1` if the effective set changed, else `0` (an already-present quad
/// is a no-op; inserting a previously-removed base quad un-suppresses it).
///
/// # Safety
/// `graph` must be a live handle; the view pointers must be valid where
/// non-null; the out-params must be writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn purrdf_graph_insert(
    graph: *mut PurrdfGraph,
    s: *const PurrdfTermView,
    p: *const PurrdfTermView,
    o: *const PurrdfTermView,
    g: *const PurrdfTermView,
    out_changed: *mut u8,
    out_error: *mut *mut PurrdfError,
) -> i32 {
    unsafe {
        ffi_try!(out_error, {
            if graph.is_null() || s.is_null() || p.is_null() || o.is_null() {
                return Err(PurrdfError::new(
                    PurrdfStatus::NullPointer,
                    "null pointer argument to purrdf_graph_insert",
                ));
            }
            let quad = quad_from_views(s, p, o, g)?;
            // A relative IRI is refused HERE, at the call that supplied it. This
            // surface is handed terms, never a document, so there is no base in scope
            // to resolve one against and none is invented.
            let changed = (*graph).0.insert(quad).map_err(|e| {
                PurrdfError::new(
                    PurrdfStatus::InvalidArgument,
                    format!("{}: {e}", e.diagnostic_code()),
                )
            })?;
            if !out_changed.is_null() {
                *out_changed = u8::from(changed);
            }
            Ok(PurrdfStatus::Ok)
        })
    }
}

/// Remove a value-quad from the effective set. Removing a delta-added quad drops
/// it; removing a base quad creates a suppression. `out_changed` (nullable)
/// receives `1` if the effective set changed.
///
/// # Safety
/// Same contract as [`purrdf_graph_insert`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn purrdf_graph_remove(
    graph: *mut PurrdfGraph,
    s: *const PurrdfTermView,
    p: *const PurrdfTermView,
    o: *const PurrdfTermView,
    g: *const PurrdfTermView,
    out_changed: *mut u8,
    out_error: *mut *mut PurrdfError,
) -> i32 {
    unsafe {
        ffi_try!(out_error, {
            if graph.is_null() || s.is_null() || p.is_null() || o.is_null() {
                return Err(PurrdfError::new(
                    PurrdfStatus::NullPointer,
                    "null pointer argument to purrdf_graph_remove",
                ));
            }
            let quad = quad_from_views(s, p, o, g)?;
            let changed = (*graph).0.remove(&quad);
            if !out_changed.is_null() {
                *out_changed = u8::from(changed);
            }
            Ok(PurrdfStatus::Ok)
        })
    }
}

/// Compact the COW delta into a fresh frozen dataset. The graph remains valid
/// (free it separately with `purrdf_graph_free`). `*out_dataset` is a
/// caller-owned handle.
///
/// # Safety
/// `graph` must be a live handle; `out_dataset` must be writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn purrdf_graph_freeze(
    graph: *const PurrdfGraph,
    out_dataset: *mut *mut PurrdfDataset,
    out_error: *mut *mut PurrdfError,
) -> i32 {
    unsafe {
        ffi_try!(out_error, {
            if graph.is_null() || out_dataset.is_null() {
                return Err(PurrdfError::new(
                    PurrdfStatus::NullPointer,
                    "null pointer argument to purrdf_graph_freeze",
                ));
            }
            let frozen = (*graph).0.freeze().map_err(|diagnostic| {
                PurrdfError::from_owned_diagnostic(PurrdfStatus::FreezeError, diagnostic)
            })?;
            *out_dataset = into_handle(PurrdfDataset::new(frozen));
            Ok(PurrdfStatus::Ok)
        })
    }
}

/// Release a graph handle. No-op on null.
///
/// # Safety
/// `graph` must be null or a live graph handle not already freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn purrdf_graph_free(graph: *mut PurrdfGraph) {
    unsafe { free_handle::<PurrdfGraph>(graph) }
}
