// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The C surface of the versioned secure profiles, driven through the `extern "C"`
//! symbols: the defaults are the frozen JSON every surface reports, a lowered budget is
//! admitted at and below its ceiling, and each refusal carries its stable code.

use std::ffi::{CStr, CString};

use purrdf::buffer::{PurrdfBuffer, purrdf_buffer_data, purrdf_buffer_free};
use purrdf::error::{
    PurrdfError, purrdf_error_code, purrdf_error_free, purrdf_error_message,
    purrdf_error_native_cause_json,
};
use purrdf::secure_profile::{purrdf_secure_profile_admit, purrdf_secure_profiles};
use purrdf::status::PurrdfStatus;

const GOLDEN: &str = include_str!("../../validate/tests/fixtures/secure-profiles-v1.json");

fn text(buffer: *mut PurrdfBuffer) -> String {
    let mut data = std::ptr::null();
    let mut len = 0;
    // SAFETY: `buffer` is a live handle returned by the call under test.
    let status = unsafe { purrdf_buffer_data(buffer, &raw mut data, &raw mut len) };
    assert_eq!(status, PurrdfStatus::Ok as i32);
    // SAFETY: `data` addresses `len` bytes owned by `buffer` until it is freed below.
    let bytes = unsafe { std::slice::from_raw_parts(data, len) }.to_vec();
    // SAFETY: the buffer is released exactly once.
    unsafe { purrdf_buffer_free(buffer) };
    String::from_utf8(bytes).expect("UTF-8 JSON")
}

fn admit(
    id: &str,
    version: u32,
    request: Option<&str>,
) -> Result<String, (i32, String, Option<String>)> {
    let id = CString::new(id).expect("no NUL");
    let request = request.map(|request| CString::new(request).expect("no NUL"));
    let mut out: *mut PurrdfBuffer = std::ptr::null_mut();
    let mut error: *mut PurrdfError = std::ptr::null_mut();
    // SAFETY: both strings are NUL-terminated and outlive the call; both out slots are
    // writable and distinct.
    let status = unsafe {
        purrdf_secure_profile_admit(
            id.as_ptr(),
            version,
            request
                .as_ref()
                .map_or(std::ptr::null(), |request| request.as_ptr()),
            &raw mut out,
            &raw mut error,
        )
    };
    if status == PurrdfStatus::Ok as i32 {
        return Ok(text(out));
    }
    // SAFETY: a failing call stored an error handle, released exactly once here.
    let (code, message, cause) = unsafe {
        let code = purrdf_error_code(error);
        let cause = purrdf_error_native_cause_json(error);
        let cause =
            (!cause.is_null()).then(|| CStr::from_ptr(cause).to_str().expect("UTF-8").to_owned());
        let message = CStr::from_ptr(purrdf_error_message(error))
            .to_str()
            .expect("UTF-8")
            .to_owned();
        purrdf_error_free(error);
        (code, message, cause)
    };
    assert_eq!(code, status);
    Err((status, message, cause))
}

#[test]
fn the_c_surface_reports_the_frozen_identity_version_and_budgets() {
    let mut out: *mut PurrdfBuffer = std::ptr::null_mut();
    // SAFETY: `out` is writable; a null error slot is allowed.
    let status = unsafe { purrdf_secure_profiles(&raw mut out, std::ptr::null_mut()) };
    assert_eq!(status, PurrdfStatus::Ok as i32);
    assert_eq!(text(out), GOLDEN.trim_end());
}

#[test]
fn a_lowered_budget_is_admitted_and_a_raised_one_is_refused_with_its_code() {
    let lowered = admit("purrdf-secure-query-execution", 1, Some(r#"{"fuel":10}"#))
        .expect("a lowered budget is admitted");
    assert!(
        lowered.contains(r#""fuel":10,"max_answers":1000000"#),
        "{lowered}"
    );
    admit("purrdf-secure-gts-import", 1, Some(r#"{"work":150000000}"#)).expect("the ceiling");
    for (id, version, request, code) in [
        (
            "purrdf-secure-query-execution",
            1,
            Some(r#"{"fuel":100000001}"#),
            "budget-above-ceiling",
        ),
        (
            "purrdf-secure-query-execution",
            1,
            Some(r#"{"nope":1}"#),
            "unknown-budget",
        ),
        (
            "purrdf-secure-query-execution",
            2,
            None,
            "unsupported-version",
        ),
        ("purrdf-secure-query", 1, None, "unknown-profile"),
        (
            "purrdf-secure-gts-import",
            1,
            Some("[]"),
            "malformed-request",
        ),
        (
            "purrdf-secure-query-execution",
            1,
            Some(r#"{"fuel":"#),
            "malformed-request",
        ),
    ] {
        let (status, message, cause) = admit(id, version, request).expect_err(code);
        assert_eq!(status, PurrdfStatus::InvalidArgument as i32, "{code}");
        // The refusal itself is the error handle's native cause, with its closed fields.
        let cause = cause.unwrap_or_else(|| panic!("{code} keeps its native cause"));
        assert!(cause.contains("profile-"), "{cause}");
        assert!(message.starts_with(&format!("{code}: ")), "{message}");
    }
}

/// The document request's `secure_profile` member reaches the C document entry point: the
/// profile's input budget refuses a document one byte over, and the document at the exact
/// budget is expanded.
#[test]
fn the_document_profile_binds_the_c_document_entry_point() {
    use purrdf::document_expansion::purrdf_document_expand;
    const SOURCE: &[u8] = br#"{"urn:p":"c"}"#;
    let run = |budget: usize| {
        let request = format!(
            r#"{{"version":1,"format":"jsonld","secure_profile":{{"id":"purrdf-secure-document-ingestion","version":1,"budgets":{{"input_bytes":{budget}}}}}}}"#
        );
        let mut output: *mut PurrdfBuffer = std::ptr::null_mut();
        let mut error: *mut PurrdfError = std::ptr::null_mut();
        // SAFETY: both inputs are readable for their lengths; both out slots are writable,
        // empty and distinct.
        let status = unsafe {
            purrdf_document_expand(
                SOURCE.as_ptr(),
                SOURCE.len(),
                request.as_ptr(),
                request.len(),
                &raw mut output,
                &raw mut error,
            )
        };
        if status == PurrdfStatus::Ok as i32 {
            return Ok(text(output));
        }
        // SAFETY: a failing call stored an error handle, released exactly once here.
        unsafe { purrdf_error_free(error) };
        Err(status)
    };
    assert_eq!(
        run(SOURCE.len()).expect("the exact budget"),
        r#"[{"urn:p":[{"@value":"c"}]}]"#
    );
    assert!(run(SOURCE.len() - 1).is_err());
}
