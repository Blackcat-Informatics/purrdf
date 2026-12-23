// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The lexical-form probe: an engine adapter is driven with two typed literals
//! that differ only in their lexical form, `"01"` and `"1"` of `xsd:integer`, and
//! must answer both as written.
//!
//! An adapter whose parser rewrites a typed literal to its canonical form answers
//! the pair as one value, which would make every case with a non-canonical lexical
//! form compare a term the case did not write. The lane refuses such an adapter
//! before it reads the corpus.

use std::path::Path;

use purrdf::xsd::datatype::XSD_INTEGER;
use purrdf_lex::json::{self, Value};

use super::{Adapter, Engine, EngineError};

fn probe_data() -> String {
    format!(
        "<http://example.org/s> <http://example.org/p> \"01\"^^<{XSD_INTEGER}>, \"1\"^^<{XSD_INTEGER}> .\n"
    )
}
const QUERY: &str = "SELECT ?o WHERE { ?s ?p ?o }\n";

fn refused(engine: &str, detail: &str) -> EngineError {
    EngineError::Protocol {
        engine: engine.to_owned(),
        detail: format!("the lexical-form probe failed: {detail}"),
    }
}

/// The lexical forms of the integer bindings of a SPARQL JSON result, in order.
fn integer_forms(engine: &str, reply: &Value) -> Result<Vec<String>, EngineError> {
    let kind = reply.get("kind").and_then(Value::as_str).unwrap_or("");
    if kind != "query-result" {
        let message = reply.get("message").and_then(Value::as_str).unwrap_or("");
        return Err(refused(
            engine,
            &format!("the adapter answered `{kind}` ({message}) to a plain query"),
        ));
    }
    let result = reply
        .get("result")
        .and_then(Value::as_str)
        .ok_or_else(|| refused(engine, "the reply carries no result text"))?;
    let document = json::read_slice(result.as_bytes(), json::Limits::DEFAULT)
        .map_err(|error| refused(engine, &format!("the result is not JSON: {error}")))?;
    let bindings = document
        .get("results")
        .and_then(|results| results.get("bindings"))
        .and_then(Value::as_array)
        .ok_or_else(|| refused(engine, "the result holds no bindings"))?;
    Ok(bindings
        .iter()
        .filter_map(|row| row.get("o"))
        .filter(|term| term.get("datatype").and_then(Value::as_str) == Some(XSD_INTEGER))
        .filter_map(|term| term.get("value").and_then(Value::as_str))
        .map(str::to_owned)
        .collect())
}

/// Accept a reply that lists `"01"` and `"1"` as written; refuse any other.
///
/// # Errors
/// Returns [`EngineError::Protocol`] naming `engine` when the reply is not a query
/// result or does not hold both lexical forms.
pub fn require_lexical_forms(engine: &str, reply: &Value) -> Result<(), EngineError> {
    let forms = integer_forms(engine, reply)?;
    if ["01", "1"]
        .iter()
        .all(|wanted| forms.iter().any(|form| form == wanted))
    {
        return Ok(());
    }
    Err(refused(
        engine,
        &format!(
            "the adapter listed the integers {forms:?} for the written \"01\" and \"1\"; it \
             normalizes typed literals, so its answers would not be about the terms the \
             cases write"
        ),
    ))
}

/// Drive `adapter` with the two literals and require both lexical forms back.
/// The probe writes its two inputs into `scratch`, an existing directory, and
/// removes them again.
///
/// # Errors
/// Refuses an unwritable scratch directory, an adapter that cannot be run, and
/// a reply that exceeds the capture limit or fails [`require_lexical_forms`].
pub fn probe_lexical_forms(adapter: &Engine, scratch: &Path) -> Result<(), EngineError> {
    let data = scratch.join("probe-data.ttl");
    let query = scratch.join("probe-query.rq");
    let write = |path: &Path, text: &str| {
        std::fs::write(path, text)
            .map_err(|error| EngineError::io(format!("write {}", path.display()), error))
    };
    write(&data, &probe_data())?;
    write(&query, QUERY)?;
    let path = |path: &Path| {
        path.to_str()
            .map(Value::from)
            .ok_or_else(|| refused(adapter.name(), "a probe path is not UTF-8"))
    };
    let request = Value::object([
        ("kind", Value::from("query-evaluation")),
        ("profile", Value::from("probe")),
        ("query", path(&query)?),
        ("base", Value::from("http://example.org/probe/query")),
        (
            "data",
            Value::array([Value::object([
                ("path", path(&data)?),
                ("format", Value::from("turtle")),
                ("base", Value::from("http://example.org/probe/data")),
            ])]),
        ),
    ]);
    let reply = adapter.invoke_bounded(&request);
    for file in [&data, &query] {
        std::fs::remove_file(file)
            .map_err(|error| EngineError::io(format!("remove {}", file.display()), error))?;
    }
    require_lexical_forms(adapter.name(), &reply?.value)
}

#[cfg(test)]
mod tests {
    use super::require_lexical_forms;
    use purrdf_lex::json::{self, Value};

    fn reply(forms: &[&str]) -> Value {
        let bindings: Vec<Value> = forms
            .iter()
            .map(|form| {
                Value::object([(
                    "o",
                    Value::object([
                        ("type", Value::from("literal")),
                        ("datatype", Value::from(super::XSD_INTEGER)),
                        ("value", Value::from(*form)),
                    ]),
                )])
            })
            .collect();
        let result = Value::object([(
            "results",
            Value::object([("bindings", Value::array(bindings))]),
        )]);
        Value::object([
            ("kind", Value::from("query-result")),
            ("result", Value::from(json::write_compact(&result).as_str())),
        ])
    }

    /// An adapter that answers the written `"01"` as `"1"` is refused by name, and
    /// one that answers both lexical forms as written is accepted.
    #[test]
    fn a_normalizing_adapter_is_refused_and_a_lexical_one_accepted() {
        let error = require_lexical_forms("engine-x", &reply(&["1"])).expect_err("normalized");
        assert!(error.to_string().contains("engine-x"), "{error}");
        assert!(require_lexical_forms("engine-x", &reply(&["1", "1"])).is_err());
        require_lexical_forms("engine-x", &reply(&["01", "1"])).expect("lexical forms kept");
        let crash = Value::object([
            ("kind", Value::from("crash")),
            ("message", Value::from("x")),
        ]);
        assert!(require_lexical_forms("engine-x", &crash).is_err());
    }
}
