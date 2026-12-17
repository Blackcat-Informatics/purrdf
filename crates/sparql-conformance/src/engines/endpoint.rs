// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The loopback SPARQL endpoint a SERVICE request reaches.
//!
//! The runner sets every proxy environment variable of the engine process to this
//! endpoint, and the Jena adapter selects it as the default proxy, so an HTTP
//! client that honours those settings sends a SERVICE request here in absolute
//! form. A declared endpoint IRI is answered from that endpoint's independently
//! parsed document; any other request is refused with a 403. The guarantee is
//! that routing, not a network sandbox: an engine that ignored proxy settings
//! could still open a socket of its own, and neither pinned engine does.

use std::borrow::Cow;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use purrdf_core::{RdfDataset, SparqlRequest, SparqlResult};
use purrdf_sparql_eval::QueryOptions;
use purrdf_sparql_results::{ResultProvenance, SparqlResultsFormat};

use super::EngineError;
use crate::{run, service};

/// The `(endpoint IRI, document)` pairs an endpoint serves.
pub type Declared = Vec<(String, Arc<RdfDataset>)>;

/// A running endpoint. [`Endpoint::finish`] stops it and returns its audit.
#[derive(Debug)]
pub struct Endpoint {
    address: SocketAddr,
    stop: Arc<AtomicBool>,
    worker: JoinHandle<Vec<String>>,
}

impl Endpoint {
    /// Serve the declared `(endpoint IRI, document)` pairs on an ephemeral
    /// loopback port.
    ///
    /// # Errors
    /// Refuses a port that cannot be bound or a worker that cannot start.
    pub fn start(declared: Declared) -> Result<Self, EngineError> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .map_err(|error| EngineError::io("bind the SERVICE endpoint", error))?;
        let address = listener
            .local_addr()
            .map_err(|error| EngineError::io("read the SERVICE endpoint address", error))?;
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let worker = std::thread::Builder::new()
            .name("service-endpoint".to_owned())
            .spawn(move || serve(&listener, &declared, &flag))
            .map_err(|error| EngineError::io("start the SERVICE endpoint", error))?;
        Ok(Self {
            address,
            stop,
            worker,
        })
    }

    /// The `host:port` an engine uses as its HTTP proxy.
    #[must_use]
    pub fn proxy(&self) -> String {
        self.address.to_string()
    }

    /// Stop serving and return one audit line per request received.
    ///
    /// # Errors
    /// Refuses a worker that panicked.
    pub fn finish(self) -> Result<Vec<String>, EngineError> {
        self.stop.store(true, Ordering::SeqCst);
        // A connection wakes the blocked accept so the worker sees the flag.
        let _ = TcpStream::connect(self.address);
        self.worker.join().map_err(|_| EngineError::Protocol {
            engine: "service-endpoint".to_owned(),
            detail: "the endpoint worker panicked".to_owned(),
        })
    }
}

fn serve(
    listener: &TcpListener,
    declared: &[(String, Arc<RdfDataset>)],
    stop: &AtomicBool,
) -> Vec<String> {
    let mut audit = Vec::new();
    for stream in listener.incoming() {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let Ok(stream) = stream else { continue };
        audit.push(handle(&stream, declared));
    }
    audit
}

struct Request {
    method: String,
    target: String,
    host: String,
    content_type: String,
    body: Vec<u8>,
}

fn read_request(stream: &TcpStream) -> Option<Request> {
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .ok()?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let mut parts = line.split_whitespace();
    let method = parts.next()?.to_owned();
    let target = parts.next()?.to_owned();
    let (mut host, mut content_type, mut length) = (String::new(), String::new(), 0_usize);
    loop {
        let mut header = String::new();
        reader.read_line(&mut header).ok()?;
        let header = header.trim_end();
        if header.is_empty() {
            break;
        }
        let (name, value) = header.split_once(':')?;
        let value = value.trim();
        match name.to_ascii_lowercase().as_str() {
            "host" => value.clone_into(&mut host),
            "content-type" => value.clone_into(&mut content_type),
            "content-length" => length = value.parse().ok()?,
            _ => {}
        }
    }
    if length > 1 << 20 {
        return None;
    }
    let mut body = vec![0_u8; length];
    reader.read_exact(&mut body).ok()?;
    Some(Request {
        method,
        target,
        host,
        content_type,
        body,
    })
}

fn respond(mut stream: &TcpStream, status: &str, media: &str, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {media}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

/// The SPARQL text of a protocol request: a `query` parameter of the URL or of a
/// form body, or a direct `application/sparql-query` body.
fn query_text(request: &Request, parameters: &str) -> Option<String> {
    let form = |text: &str| {
        text.split('&').find_map(|pair| {
            let (name, value) = pair.split_once('=')?;
            (name == "query")
                .then(|| {
                    purrdf_lex::percent::decode_form(value)
                        .ok()
                        .map(Cow::into_owned)
                })
                .flatten()
        })
    };
    if request.method == "POST" {
        let body = std::str::from_utf8(&request.body).ok()?;
        if request.content_type.starts_with("application/sparql-query") {
            return Some(body.to_owned());
        }
        return form(body).or_else(|| form(parameters));
    }
    form(parameters)
}

fn handle(stream: &TcpStream, declared: &[(String, Arc<RdfDataset>)]) -> String {
    let Some(request) = read_request(stream) else {
        respond(
            stream,
            "400 Bad Request",
            "text/plain",
            b"unreadable request",
        );
        return "unreadable request".to_owned();
    };
    let (location, parameters) = request
        .target
        .split_once('?')
        .unwrap_or((request.target.as_str(), ""));
    let endpoint = if location.starts_with("http://") {
        location.to_owned()
    } else {
        format!("http://{}{location}", request.host)
    };
    let Some((_, data)) = declared.iter().find(|(iri, _)| *iri == endpoint) else {
        respond(
            stream,
            "403 Forbidden",
            "text/plain",
            b"undeclared endpoint",
        );
        return format!("{} {endpoint} -> 403 undeclared", request.method);
    };
    let Some(text) = query_text(&request, parameters) else {
        respond(stream, "400 Bad Request", "text/plain", b"no query");
        return format!("{} {endpoint} -> 400 no query", request.method);
    };
    match answer(data, &text) {
        Ok(body) => {
            respond(
                stream,
                "200 OK",
                SparqlResultsFormat::Json.media_type(),
                &body,
            );
            format!("{} {endpoint} -> 200", request.method)
        }
        Err(detail) => {
            respond(
                stream,
                "500 Internal Server Error",
                "text/plain",
                detail.as_bytes(),
            );
            format!("{} {endpoint} -> 500 {detail}", request.method)
        }
    }
}

fn answer(data: &Arc<RdfDataset>, text: &str) -> Result<Vec<u8>, String> {
    let engine = run::query_eval_engine();
    let remote = service::build_acquired(&[]);
    let options = QueryOptions::new();
    let result: SparqlResult = engine
        .query_with_source(
            data,
            SparqlRequest {
                query: text,
                base_iri: None,
                substitutions: &[],
            },
            &remote,
            &options,
        )
        .map_err(|error| error.to_string())?;
    purrdf_sparql_results::serialize(
        &result,
        SparqlResultsFormat::Json,
        &ResultProvenance::default(),
        None,
    )
    .map(|outcome| outcome.bytes)
    .map_err(|error| error.to_string())
}
