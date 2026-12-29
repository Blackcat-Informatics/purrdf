// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! A host that evaluates no SPARQL implements the exchange with this crate alone.

use std::cell::Cell;
use std::time::Duration;

use purrdf_http::{
    HttpBodyError, HttpExchange, HttpExchangeRequest, HttpFailure, HttpMethod, HttpOutcome,
    HttpResponse, HttpStatus,
};
use purrdf_lex::allocation::{Admission, Ceiling, Memory, StorageError};

const ANSWER: &[u8] = b"stored";

/// A write-only host that counts the `PUT` requests it sends.
#[derive(Default)]
struct Writer {
    sent: Cell<usize>,
}

impl Writer {
    fn send(&self, method: HttpMethod) -> Result<(), &'static str> {
        if method != HttpMethod::Put {
            return Err("only PUT is carried out");
        }
        self.sent.set(self.sent.get() + 1);
        Ok(())
    }
}

impl HttpExchange for Writer {
    fn exchange(&self, request: HttpExchangeRequest<'_>) -> Result<HttpOutcome, HttpFailure> {
        self.send(request.method)
            .map_err(|message| HttpFailure::Denied(message.to_owned()))?;
        Ok(HttpOutcome::Response(HttpResponse::new(
            HttpStatus::OK,
            ANSWER.to_vec(),
        )))
    }

    fn exchange_with_memory(
        &self,
        request: HttpExchangeRequest<'_>,
        memory: &mut Memory<'_, dyn Admission>,
    ) -> Option<Result<Vec<u8>, HttpBodyError>> {
        Some(match self.send(request.method) {
            Ok(()) => memory.collect(ANSWER.iter().copied()).map_err(Into::into),
            Err(message) => Err(match memory.string(message) {
                Ok(text) => HttpFailure::Denied(text).into(),
                Err(error) => error.into(),
            }),
        })
    }
}

fn request(method: HttpMethod) -> HttpExchangeRequest<'static> {
    HttpExchangeRequest {
        method,
        target: "https://example.org/resource",
        fixed_headers: &[("content-type", "text/turtle")],
        profile_headers: &[],
        body: b"<> a <https://example.org/Note> .",
        timeout: Duration::from_secs(5),
        stop: None,
    }
}

/// The body is admitted by the caller's memory, and a refusal reaches the caller as a
/// storage error rather than as a failed exchange. A method the host does not carry
/// out is denied with nothing sent.
#[test]
fn a_write_host_answers_in_the_callers_memory() {
    let host = Writer::default();
    let mut ample = Ceiling(1024);
    let mut scarce = Ceiling(1);
    let exchange = |method, admission: &mut Ceiling| {
        let admission: &mut dyn Admission = admission;
        host.exchange_with_memory(request(method), &mut Memory::new(admission))
            .expect("this host has the memory path")
    };
    assert_eq!(exchange(HttpMethod::Put, &mut ample), Ok(ANSWER.to_vec()));
    assert_eq!(
        exchange(HttpMethod::Put, &mut scarce),
        Err(HttpBodyError::Storage(StorageError::AdmissionFailed))
    );
    assert_eq!(host.sent.get(), 2);

    assert_eq!(
        exchange(HttpMethod::Delete, &mut scarce),
        Err(HttpBodyError::Storage(StorageError::AdmissionFailed))
    );
    assert!(matches!(
        exchange(HttpMethod::Delete, &mut ample),
        Err(HttpBodyError::Failure(HttpFailure::Denied(_)))
    ));
    assert!(matches!(
        host.exchange(request(HttpMethod::Delete)),
        Err(HttpFailure::Denied(_))
    ));
    assert_eq!(host.sent.get(), 2);
}
