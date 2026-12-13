// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The versioned secure profiles, read through the shared string boundary.
//!
//! No profile applies unless a caller selects one. Both entry points return the
//! boundary's compact JSON in a [`PurrdfBuffer`]; a refusal is
//! [`PurrdfStatus::InvalidArgument`] whose message begins with the refusal's stable code
//! (`unknown-profile`, `unsupported-version`, `unknown-budget`, `budget-above-ceiling`,
//! `malformed-request`).
//!
//! Admission returns the limits and bounds no operation: the host passes the admitted
//! ceilings to the query, reasoning or GTS import it runs. Only a document request or
//! RDF input options that name the document ingestion profile apply it themselves.

use std::os::raw::c_char;

use crate::buffer::PurrdfBuffer;
use crate::error::PurrdfError;
use crate::handles::into_handle;
use crate::status::PurrdfStatus;
use crate::{cstr_to_str, opt_cstr_to_str};

/// Write every secure profile at its defaults, as one JSON array, to `*out_buffer`.
/// Release the buffer with `purrdf_buffer_free`.
///
/// # Safety
/// `out_buffer` must be a writable pointer; `out_error` must be null or writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn purrdf_secure_profiles(
    out_buffer: *mut *mut PurrdfBuffer,
    out_error: *mut *mut PurrdfError,
) -> i32 {
    // SAFETY: the caller's contract above; `*out_buffer` is written only after every
    // fallible step succeeded.
    unsafe {
        ffi_try!(out_error, {
            if out_buffer.is_null() {
                return Err(PurrdfError::new(
                    PurrdfStatus::NullPointer,
                    "null out_buffer argument to purrdf_secure_profiles",
                ));
            }
            let json = purrdf_validate::profile::describe_all_json();
            *out_buffer = into_handle(PurrdfBuffer::from(json.into_bytes()));
            Ok(PurrdfStatus::Ok)
        })
    }
}

/// Select the profile `id` at `version`, apply `request` (null, or a NUL-terminated JSON
/// object of budget names to lowered values) and write the admitted profile as a JSON
/// object to `*out_buffer`. A budget may be lowered and never raised.
///
/// Returns `PURRDF_STATUS_INVALID_ARGUMENT` for an unknown identifier or version, an
/// unknown budget, a budget above its ceiling and a malformed request. Release the buffer
/// with `purrdf_buffer_free` and the error with `purrdf_error_free`.
///
/// # Safety
/// `id` must be a NUL-terminated C string; `request` must be null or a NUL-terminated C
/// string; `out_buffer` must be a writable pointer; `out_error` must be null or writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn purrdf_secure_profile_admit(
    id: *const c_char,
    version: u32,
    request: *const c_char,
    out_buffer: *mut *mut PurrdfBuffer,
    out_error: *mut *mut PurrdfError,
) -> i32 {
    // SAFETY: the caller's contract above; null `id` and `out_buffer` are checked here and
    // `*out_buffer` is written only after admission succeeded.
    unsafe {
        ffi_try!(out_error, {
            if id.is_null() || out_buffer.is_null() {
                return Err(PurrdfError::new(
                    PurrdfStatus::NullPointer,
                    "null pointer argument to purrdf_secure_profile_admit",
                ));
            }
            let id = cstr_to_str(id)?;
            let request = opt_cstr_to_str(request)?.unwrap_or("");
            let json = purrdf_validate::profile::admit_json(id, i64::from(version), request)
                .map_err(PurrdfError::profile)?;
            *out_buffer = into_handle(PurrdfBuffer::from(json.into_bytes()));
            Ok(PurrdfStatus::Ok)
        })
    }
}
