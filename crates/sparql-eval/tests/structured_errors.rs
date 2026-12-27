// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Borrow original evaluator payloads through the generic consumer, on every host.

use purrdf_core::{ResourceDimension, StopCause, TrippedGovernor};
use purrdf_sparql_algebra::SparqlParser;
use purrdf_sparql_eval::{
    AdmittedResolvedBindings, EvalError, NativeDiagnostic, NativeDiagnosticKind, RemoteError,
    RetainedDiagnostic, ServiceBuildError, ServiceCapability, ServiceDenial, UnsupportedKind,
    UserFunctionRefusal, WorkspaceCapability,
};
use purrdf_testkit::error_capture::{CallerRefusal, Capture};
use thin_rust_alloc_probe::{CountingAllocator, CurrentThreadWindow};
use thin_rust_error::ErrorValue;

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

#[derive(Debug)]
struct RefusingPresentation {
    calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    limit: u64,
}

impl core::fmt::Display for RefusingPresentation {
    fn fmt(&self, out: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        out.write_str("original partial presentation")?;
        Err(core::fmt::Error)
    }
}

impl std::error::Error for RefusingPresentation {}

impl thin_rust_error::StructuredError for RefusingPresentation {
    fn visit<'error>(&'error self, visitor: &mut dyn thin_rust_error::ErrorVisitor<'error>) {
        let Self { calls: _, limit } = self;
        visitor.variant("caller-presentation-refusal");
        visitor.value(Some("limit"), ErrorValue::Unsigned(u128::from(*limit)));
    }
}

fn erased_function_causes_keep_original_fields_and_identity_without_rendering() {
    let error =
        EvalError::FunctionAdmission(UserFunctionRefusal::new(CallerRefusal { limit: u128::MAX }));
    let clone = error.clone();
    assert_eq!(error, clone);
    let events = Vec::with_capacity(4);
    let window = CurrentThreadWindow::open();
    let capture = Capture::read_with_buffer(&error, events);
    assert_eq!(window.close().allocations, 0);
    let cause = capture.child("cause").child("cause");
    assert_eq!(cause.code, "caller-refused");
    assert!(matches!(
        cause.field("limit"),
        ErrorValue::Unsigned(u128::MAX)
    ));
    let source = std::error::Error::source(&error).unwrap();
    assert_eq!(
        source.downcast_ref::<CallerRefusal>().unwrap().limit,
        u128::MAX
    );
    drop(error);
    assert_eq!(
        Capture::read(&clone).child("cause").child("cause").code,
        "caller-refused"
    );
}

fn parsed_errors_and_optional_classifications_keep_their_native_shapes() {
    let error = EvalError::from(SparqlParser::new().parse_query("%").unwrap_err());
    let capture = Capture::read(&error);
    assert_eq!(capture.code, "sparql-eval-parse");
    let lexical = capture.child("cause").child("reason");
    assert!(matches!(
        lexical.field("character"),
        ErrorValue::Character('%')
    ));
    for kind in [None, Some(UnsupportedKind::CustomFunction)] {
        let error = EvalError::Unsupported {
            what: "original construct".into(),
            kind,
        };
        let capture = Capture::read(&error);
        assert!(matches!(
            capture.field("what"),
            ErrorValue::Text("original construct")
        ));
        if kind.is_some() {
            assert_eq!(
                capture.child("kind").code,
                "sparql-unsupported-custom-function"
            );
        } else {
            assert!(matches!(capture.field("kind"), ErrorValue::Absent));
        }
    }
}

fn service_categories_preserve_external_messages_and_governor_quantities() {
    let endpoint = "https://example.org/service";
    let refusal = RemoteError::Denied(ServiceDenial::new(
        endpoint,
        ServiceCapability::Credentials,
        "caller policy",
    ));
    let fields = Capture::read(&refusal).child("cause");
    assert!(matches!(fields.field("endpoint"), ErrorValue::Identifier(value) if value == endpoint));
    assert!(matches!(
        fields.field("detail"),
        ErrorValue::Message("caller policy")
    ));
    assert_eq!(
        fields.child("withheld").code,
        "service-capability-credentials"
    );
    for error in [
        RemoteError::Transport("host transport".into()),
        RemoteError::Decode("host decode".into()),
        RemoteError::Unconfigured("host routing".into()),
    ] {
        assert!(matches!(
            Capture::read(&error).field("message"),
            ErrorValue::Message(_)
        ));
    }
    for error in [
        RemoteError::Governed(TrippedGovernor::Budget {
            dimension: ResourceDimension::Bytes,
            limit: u64::MAX,
            consumed: u64::MAX - 1,
        }),
        RemoteError::GovernedAfterCompletion(TrippedGovernor::Refused {
            dimension: ResourceDimension::RemoteRequests,
            limit: u64::MAX - 1,
            estimate: u64::MAX,
        }),
    ] {
        let governor = Capture::read(&error).child("governor");
        let count = if governor.code == "governor-budget" {
            "consumed"
        } else {
            "estimate"
        };
        assert!(
            matches!(governor.field(count), ErrorValue::Unsigned(value) if value >= u128::from(u64::MAX - 1))
        );
        assert!(
            matches!(governor.field("limit"), ErrorValue::Unsigned(value) if value >= u128::from(u64::MAX - 1))
        );
        assert_ne!(governor.child("dimension").code, "");
    }
    let stopped = RemoteError::Governed(TrippedGovernor::Stopped {
        cause: StopCause::Cancelled,
    });
    assert_eq!(
        Capture::read(&stopped)
            .child("governor")
            .child("cause")
            .code,
        "stop-cancelled"
    );
}

fn xpath_actual_refusals_keep_profile_offsets_and_full_width_resource_counts() {
    use purrdf_core::xsd_regex::xpath::{self, Limits, Profile, Resource};
    let flags = xpath::compile(Profile::Xpath31, "a", "z", Limits::default()).unwrap_err();
    let error = EvalError::XPathRegex(flags);
    let cause = Capture::read(&error).child("cause");
    assert_eq!(cause.code, "xpath-invalid-flags");
    assert!(matches!(cause.field("flag"), ErrorValue::Character('z')));
    assert!(matches!(cause.field("offset"), ErrorValue::ByteCount(0)));
    assert_eq!(cause.child("profile").code, "xpath-profile-3.1-2017-03-21");
    let refusal = Limits::default()
        .with(Resource::PatternBytes, 0)
        .admit(Resource::PatternBytes, u128::MAX)
        .unwrap_err();
    let capture = Capture::read(&refusal);
    assert!(matches!(
        capture.field("required"),
        ErrorValue::Unsigned(u128::MAX)
    ));
    assert!(matches!(capture.field("limit"), ErrorValue::Unsigned(0)));
    let source = xpath::compile(
        Profile::Xpath20,
        "a",
        "",
        Limits::default().with(Resource::PatternBytes, 0),
    )
    .unwrap_err();
    assert_eq!(
        Capture::read(&source).child("cause").child("resource").code,
        "xpath-resource-pattern-bytes"
    );
}

fn admitted_diagnostics_borrow_original_text_and_clone_the_same_owner() {
    use purrdf_core::{RdfDatasetBuilder, SparqlEngine as _, SparqlRequest};
    use purrdf_sparql_eval::NativeSparqlEngine;
    use std::sync::Arc;

    let workspace = WorkspaceCapability::default();
    let diagnostic = NativeDiagnostic::render(
        NativeDiagnosticKind::Internal,
        "original native message",
        &workspace,
    )
    .unwrap();
    let original = diagnostic.message().as_ptr();
    let events = Vec::with_capacity(4);
    let window = CurrentThreadWindow::open();
    let clone = diagnostic.clone();
    let capture = Capture::read_with_buffer(&clone, events);
    assert_eq!(window.close().allocations, 0);
    assert!(matches!(capture.field("text"), ErrorValue::Text(text) if text.as_ptr() == original));
    assert_eq!(capture.child("kind").code, "sparql-native-internal");
    drop(diagnostic);
    assert_eq!(clone.message(), "original native message");
    let retained =
        RetainedDiagnostic::render("original-code", &"original detail", &workspace).unwrap();
    let error = EvalError::RetainedDiagnostic(retained);
    assert!(
        std::error::Error::source(&error)
            .unwrap()
            .source()
            .is_some()
    );
    assert_eq!(
        Capture::read(&error).child("cause").child("cause").code,
        "rdf-diagnostic"
    );
    let engine = NativeSparqlEngine::new();
    let dataset = Arc::new(RdfDatasetBuilder::new().freeze().unwrap());
    let query = String::from("ASK { SERVICE <https://example.org/unconfigured> { ?s ?p ?o } }");
    let report = engine
        .query(
            &dataset,
            SparqlRequest {
                query: &query,
                base_iri: None,
                substitutions: &[],
            },
        )
        .unwrap_err();
    drop(query);
    drop(dataset);
    drop(engine);
    let copy = report.clone();
    drop(report);
    let original: &(dyn std::error::Error + 'static) = copy.native_cause().unwrap();
    let original = original.downcast_ref::<EvalError>().unwrap();
    let EvalError::ServiceUnconfigured { endpoint, cause } = original else {
        panic!("the actual query must retain its unconfigured-service refusal");
    };
    assert_eq!(endpoint, "https://example.org/unconfigured");
    assert_eq!(cause, &RemoteError::NoSource);
    let reported = Capture::read(&copy)
        .child("attachments")
        .child("native_cause");
    assert_eq!(reported.code, "sparql-eval-service-unconfigured");
    assert!(
        matches!(reported.field("endpoint"), ErrorValue::Identifier(iri) if iri == endpoint.as_str())
    );
    let cause = reported.child("cause");
    assert_eq!(cause.code, "service-no-source");

    let failed = EvalError::remote(
        "https://example.org/down",
        RemoteError::Transport("connection refused".into()),
    );
    let reported = Capture::read(&failed);
    assert_eq!(reported.code, "sparql-eval-remote");
    assert!(
        matches!(reported.field("endpoint"), ErrorValue::Identifier(iri) if iri == "https://example.org/down")
    );
    let cause = reported.child("cause");
    assert_eq!(cause.code, "service-transport");
    assert!(matches!(
        cause.field("message"),
        ErrorValue::Message("connection refused")
    ));

    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let error = purrdf_sparql_eval::RetainedNativeFailure::error(
        NativeDiagnosticKind::Function,
        RefusingPresentation {
            calls: Arc::clone(&calls),
            limit: u64::MAX,
        },
        &WorkspaceCapability::resident(),
    );
    let report = purrdf_sparql_eval::EvaluationFailure::Evaluation(error).into_diagnostic();
    assert_eq!(
        report.code,
        EvalError::UnstableNativeDiagnostic
            .diagnostic_code()
            .unwrap()
    );
    assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 1);
    let copy = report.clone();
    drop(report);
    let original = Capture::read(&copy)
        .child("attachments")
        .child("native_cause")
        .child("cause")
        .child("cause");
    assert_eq!(original.code, "caller-presentation-refusal");
    assert!(
        matches!(original.field("limit"), ErrorValue::Unsigned(value) if value == u128::from(u64::MAX))
    );
    let mut source = std::error::Error::source(&copy);
    loop {
        let current = source.expect("the original caller source remains reachable");
        if let Some(original) = current.downcast_ref::<RefusingPresentation>() {
            assert_eq!(original.limit, u64::MAX);
            break;
        }
        source = current.source();
    }
    assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 1);
}

fn actual_service_builder_preserves_original_failure_under_its_admission() {
    let workspace = WorkspaceCapability::default();
    let error = AdmittedResolvedBindings::try_build(&workspace, |memory| {
        Err(ServiceBuildError::Remote(RemoteError::HostDenied {
            endpoint: memory.string("https://example.org/service")?,
            message: memory.string("original host policy")?,
        }))
    })
    .unwrap_err();
    let admitted = Capture::read(&error).child("cause");
    assert_eq!(admitted.code, "service-admitted-error");
    let original = admitted.child("cause");
    assert_eq!(original.code, "service-host-denied");
    assert!(matches!(
        original.field("message"),
        ErrorValue::Message("original host policy")
    ));
    assert!(
        std::error::Error::source(&error)
            .unwrap()
            .source()
            .is_some()
    );
}

purrdf_testkit::harness_main!(
    erased_function_causes_keep_original_fields_and_identity_without_rendering,
    parsed_errors_and_optional_classifications_keep_their_native_shapes,
    service_categories_preserve_external_messages_and_governor_quantities,
    xpath_actual_refusals_keep_profile_offsets_and_full_width_resource_counts,
    admitted_diagnostics_borrow_original_text_and_clone_the_same_owner,
    actual_service_builder_preserves_original_failure_under_its_admission,
);
